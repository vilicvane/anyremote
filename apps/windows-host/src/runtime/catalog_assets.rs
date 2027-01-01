//! Read-only directory and configured-launcher assets. Retain the admitted
//! identity until publication, independently of attachments and input.
use super::*;
use crate::{applications::Launcher, window_icon, window_progress, window_thumbnail};
use anyremote_session::{
    TaskbarProgress, TaskbarState, TaskbarValue, WindowAsset, WindowAssetKind, WindowBitmap,
    WindowPng,
};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, mpsc as channel},
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
};

const CATALOG_ICON_EDGE: u32 = 128;

struct Request {
    connection: u64,
    id: RequestId,
    target: Target,
    cancel: window_thumbnail::Cancellation,
}

enum Target {
    Window {
        window: u64,
        app: u64,
        kind: WindowAssetKind,
    },
    Launcher(Launcher),
}
impl Target {
    fn thumbnail(&self) -> bool {
        matches!(
            self,
            Self::Window {
                kind: WindowAssetKind::Thumbnail,
                ..
            }
        )
    }
    fn window(&self) -> Option<u64> {
        match self {
            Self::Window { window, .. } => Some(*window),
            Self::Launcher(_) => None,
        }
    }
}
enum Asset {
    Window(WindowAsset),
    Launcher(Option<WindowBitmap>),
}

#[cfg(test)]
type TestReader = Arc<
    dyn Fn(&TrackedWindow, WindowAssetKind, &window_thumbnail::Cancellation) -> Result<WindowAsset>
        + Send
        + Sync,
>;

#[cfg(test)]
type TestLauncherReader = Arc<
    dyn Fn(&Launcher, &window_thumbnail::Cancellation) -> Result<Option<WindowBitmap>>
        + Send
        + Sync,
>;

pub(super) struct Assets {
    pending: HashMap<u64, Request>,
    next: u64,
    completed: channel::SyncSender<(u64, Result<Asset>)>,
    results: channel::Receiver<(u64, Result<Asset>)>,
    wake: Arc<OwnedHandle>,
    software: bool,
    #[cfg(test)]
    test_reader: Option<TestReader>,
    #[cfg(test)]
    test_launcher_reader: Option<TestLauncherReader>,
}

impl Assets {
    pub(super) fn new(software: bool) -> Result<Self> {
        let (completed, results) = channel::sync_channel(8);
        // SAFETY: only the actor consumes this auto-reset event. Workers retain
        // their Arc until publishing the result and signaling the borrowed handle.
        let raw = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: CreateEventW returned a new owned handle.
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.0) });
        Ok(Self {
            pending: HashMap::new(),
            next: 0,
            completed,
            results,
            wake,
            software,
            #[cfg(test)]
            test_reader: None,
            #[cfg(test)]
            test_launcher_reader: None,
        })
    }
    pub(super) fn event(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn start(
        &mut self,
        connection: u64,
        id: RequestId,
        app: u64,
        target: TrackedWindow,
        kind: WindowAssetKind,
    ) -> Result<()> {
        let admitted = Target::Window {
            window: target.id().value(),
            app,
            kind,
        };
        let software = self.software;
        #[cfg(test)]
        let test_reader = self.test_reader.clone();
        self.start_read(connection, id, admitted, move |cancel| {
            #[cfg(test)]
            if let Some(reader) = &test_reader {
                return reader(&target, kind, &cancel).map(Asset::Window);
            }
            read(&target, kind, &cancel, software).map(Asset::Window)
        })
    }

    fn start_launcher(&mut self, connection: u64, id: RequestId, launcher: Launcher) -> Result<()> {
        let admitted = Target::Launcher(launcher.clone());
        #[cfg(test)]
        let test_reader = self.test_launcher_reader.clone();
        self.start_read(connection, id, admitted, move |cancel| {
            #[cfg(test)]
            if let Some(reader) = &test_reader {
                return reader(&launcher, &cancel).map(Asset::Launcher);
            }
            ensure!(!cancel.cancelled(), "launcher icon request was cancelled");
            let _pixels = native::PhysicalPixels::new()?;
            let _apartment = native::SingleThreadedApartment::new()?;
            let image = match &launcher.target {
                crate::applications::LauncherTarget::Executable { executable, .. } => {
                    window_icon::read_executable(executable, CATALOG_ICON_EDGE)?
                }
                crate::applications::LauncherTarget::AppUserModelId(aumid) => {
                    window_icon::read_apps_folder_icon(aumid, CATALOG_ICON_EDGE)?
                }
            }
            .map(|image| WindowBitmap {
                width: image.width,
                height: image.height,
                rgba: image.rgba,
            });
            Ok(Asset::Launcher(image))
        })
    }

    fn start_read(
        &mut self,
        connection: u64,
        id: RequestId,
        target: Target,
        read: impl FnOnce(window_thumbnail::Cancellation) -> Result<Asset> + Send + 'static,
    ) -> Result<()> {
        ensure!(self.pending.len() < 8, "catalog asset workers are busy");
        for existing in self.pending.values() {
            ensure!(
                existing.connection != connection || existing.id != id,
                "asset request ID is already in use"
            );
            ensure!(
                !target.thumbnail() || !existing.target.thumbnail(),
                "thumbnail capture is busy"
            );
        }
        self.next = self
            .next
            .checked_add(1)
            .context("asset sequence exhausted")?;
        let sequence = self.next;
        let cancel = window_thumbnail::Cancellation::new()?;
        let request = Request {
            connection,
            id,
            target,
            cancel: cancel.clone(),
        };
        let completed = self.completed.clone();
        let wake = self.wake.clone();
        std::thread::Builder::new()
            .name("catalog-asset".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(cancel)))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("catalog asset worker panicked")));
                if completed.send((sequence, result)).is_ok() {
                    // SAFETY: this worker retains the event and only signals it.
                    let _ = unsafe { SetEvent(HANDLE(wake.as_raw_handle())) };
                }
            })?;
        self.pending.insert(sequence, request);
        Ok(())
    }
    /// Replace only native asset acquisition. Admission, the real worker,
    /// completion channel/event and actor publication remain production code.
    #[cfg(test)]
    pub(super) fn test_reader(&mut self, reader: TestReader) {
        assert!(self.pending.is_empty());
        self.test_reader = Some(reader);
    }
    #[cfg(test)]
    pub(super) fn test_launcher_reader(&mut self, reader: TestLauncherReader) {
        assert!(self.pending.is_empty());
        self.test_launcher_reader = Some(reader);
    }
    #[cfg(test)]
    pub(super) fn test_pending_len(&self) -> usize {
        self.pending.len()
    }
    pub(super) fn cancel(&self, connection: Option<u64>, window: Option<u64>) {
        for request in self.pending.values().filter(|r| {
            connection.is_none_or(|c| c == r.connection)
                && window.is_none_or(|w| Some(w) == r.target.window())
        }) {
            let _ = request.cancel.cancel();
        }
    }
}
impl Drop for Assets {
    fn drop(&mut self) {
        self.cancel(None, None);
    }
}

fn read(
    target: &TrackedWindow,
    kind: WindowAssetKind,
    cancel: &window_thumbnail::Cancellation,
    software: bool,
) -> Result<WindowAsset> {
    let _pixels = native::PhysicalPixels::new()?;
    let _sta;
    let _mta;
    if matches!(kind, WindowAssetKind::Icon) {
        _sta = native::SingleThreadedApartment::new()?;
    } else {
        _mta = native::Apartment::new()?;
    }
    target.validate()?;
    let asset = match kind {
        WindowAssetKind::Icon => window_icon::read(target, CATALOG_ICON_EDGE)?.map(|image| {
            WindowAsset::Icon(WindowBitmap {
                width: image.width,
                height: image.height,
                rgba: image.rgba,
            })
        }),
        WindowAssetKind::Thumbnail => match window_thumbnail::read(target, cancel, software) {
            Ok(image) => image.map(|image| {
                WindowAsset::Thumbnail(WindowPng {
                    width: image.width,
                    height: image.height,
                    png: image.png,
                })
            }),
            Err(error) if error.is::<window_thumbnail::Unavailable>() => None,
            Err(error) => return Err(error),
        },
        WindowAssetKind::TaskbarProgress => window_progress::read(target)?.map(|progress| {
            use window_progress::State;
            WindowAsset::TaskbarProgress(TaskbarProgress {
                state: match progress.state {
                    State::NoProgress => TaskbarState::None,
                    State::Indeterminate => TaskbarState::Indeterminate,
                    State::Normal => TaskbarState::Normal,
                    State::Paused => TaskbarState::Paused,
                    State::Error => TaskbarState::Error,
                },
                value: progress.value.map(|v| TaskbarValue {
                    completed: v.completed,
                    total: v.total,
                }),
            })
        }),
    };
    target.validate()?;
    Ok(asset.unwrap_or(WindowAsset::Unavailable(kind)))
}

impl Runtime {
    pub(super) fn clear_asset_changes(&mut self) {
        if let Some(changes) = &mut self.asset_changes {
            // Empty replacement performs no native query and cannot exceed
            // capacity. It fences queued hints on failed observation/revocation.
            let _ = changes.replace(std::iter::empty());
        }
    }

    pub(super) fn refresh_asset_changes(&mut self) {
        if !self.authority.allowed()
            || self.input_desktop.current().state
                != anyremote_session::InputDesktopState::DefaultActive
        {
            self.clear_asset_changes();
            return;
        }
        let Some(changes) = &mut self.asset_changes else {
            return;
        };
        let roots = self
            .catalog
            .members
            .values()
            .filter(|member| {
                member.role == WindowRole::Independent
                    && (member.snapshot.visible || member.snapshot.minimized)
            })
            .map(|member| &member.target);
        if let Err(error) = changes.replace(roots) {
            // replace cleared the old grant. Retry only after another catalog
            // observation, without adding a metadata polling timer.
            crate::diagnostic!("catalog asset registrations: {error:#}");
        }
    }

    pub(super) fn announce_asset_changes(&mut self) {
        let Some(changes) = &mut self.asset_changes else {
            return;
        };
        let changed = changes.drain();
        for window_id in changed {
            // Only reread authority/lifetime for hinted roots. A spoofed or
            // reused HWND cannot cause publication or grow worker queues.
            if self.asset_target(window_id).is_ok() {
                self.broadcast(ServerEvent::WindowAssetChanged {
                    window_id,
                    kind: WindowAssetKind::TaskbarProgress,
                });
            }
        }
    }

    fn asset_target(&mut self, window: u64) -> Result<(u64, TrackedWindow)> {
        ensure!(
            self.ordinary_desktop_ready(),
            "ordinary Windows desktop is unavailable"
        );
        self.require_observed()?;
        let member = self
            .catalog
            .members
            .get(&window)
            .context("window is outside the authorized catalog")?;
        ensure!(
            member.role == WindowRole::Independent
                && (member.snapshot.visible || member.snapshot.minimized),
            "window is not an authorized directory root"
        );
        member.target.validate()?;
        ensure!(
            self.ordinary_desktop_ready(),
            "desktop changed while validating the window"
        );
        Ok((member.app_id, member.target.clone()))
    }
    pub(super) fn begin_asset(
        &mut self,
        connection: u64,
        id: RequestId,
        window: u64,
        kind: WindowAssetKind,
    ) -> Result<()> {
        let (app, target) = self.asset_target(window)?;
        self.assets.start(connection, id, app, target, kind)
    }
    pub(super) fn begin_launcher_icon(
        &mut self,
        connection: u64,
        id: RequestId,
        launcher_id: &str,
    ) -> Result<()> {
        ensure!(
            self.ordinary_desktop_ready(),
            "ordinary Windows desktop is unavailable"
        );
        self.applications.sync_installed();
        let Some(launcher) = self.applications.launcher(launcher_id).cloned() else {
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id: id,
                    attachment: None,
                    error: Self::failure(ErrorCode::UnknownLauncher, "unknown launcher ID"),
                },
            );
            return Ok(());
        };
        // This is an in-memory configuration lookup, not catalog discovery or
        // a file read. All native extraction runs in the shared bounded lane.
        self.assets.start_launcher(connection, id, launcher)
    }
    pub(super) fn complete_assets(&mut self) {
        while let Ok((sequence, result)) = self.assets.results.try_recv() {
            let Some(request) = self.assets.pending.remove(&sequence) else {
                continue;
            };
            if !self.clients.contains_key(&request.connection) {
                continue;
            }
            let checked = result.and_then(|asset| {
                ensure!(
                    !request.cancel.cancelled(),
                    "catalog asset authorization was interrupted"
                );
                let event = match (request.target, asset) {
                    (Target::Window { window, app, .. }, Asset::Window(asset)) => {
                        let (current_app, _) = self.asset_target(window)?;
                        ensure!(current_app == app, "window authorization changed");
                        ServerEvent::WindowAsset {
                            request_id: request.id,
                            window_id: window,
                            asset,
                        }
                    }
                    (Target::Launcher(launcher), Asset::Launcher(image)) => {
                        ensure!(
                            self.ordinary_desktop_ready(),
                            "ordinary Windows desktop is unavailable"
                        );
                        ensure!(
                            self.applications.launcher(&launcher.id) == Some(&launcher),
                            "configured launcher authorization changed"
                        );
                        ServerEvent::LauncherIcon {
                            request_id: request.id,
                            launcher_id: launcher.id,
                            image,
                        }
                    }
                    _ => anyhow::bail!("asset result does not match the admitted request"),
                };
                event.validate()?;
                Ok(event)
            });
            let event = checked.unwrap_or_else(|e| ServerEvent::Error {
                request_id: request.id,
                attachment: None,
                error: Self::failure(control_error_code(&e), e),
            });
            self.control_event(request.connection, event);
        }
    }
}
