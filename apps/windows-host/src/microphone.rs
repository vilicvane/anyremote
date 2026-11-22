//! An explicitly configured virtual-microphone ingress. Network data can never
//! choose an endpoint or create a route. Endpoint exit is observed independently
//! of revocation, which immediately rejects further PCM and clears queued data.
use anyhow::{Context, Result, ensure};
use anyremote_session::{RequestId, audio::PcmFrame};
use anyremote_windows_audio_render::{Endpoint, Playback};
use anyremote_windows_control::TrackedWindow;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
    UI::WindowsAndMessaging::{GW_OWNER, GetForegroundWindow, GetWindow},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub connection: u64,
    pub attachment: u64,
    pub generation: u64,
}

#[derive(Default)]
struct Ingress {
    revoked: bool,
    sequence: u64,
}
impl Ingress {
    fn admit(&mut self, scope: Scope, frame: &PcmFrame) -> Result<bool> {
        frame.validate()?;
        ensure!(!self.revoked, "microphone route was revoked");
        ensure!(
            frame.header.attachment == scope.attachment
                && frame.header.generation == scope.generation,
            "microphone packet belongs to another generation"
        );
        if frame.header.sequence <= self.sequence {
            return Ok(false);
        }
        self.sequence = frame.header.sequence;
        Ok(true)
    }
}

struct Shared {
    output: Playback,
    ingress: Mutex<Ingress>,
    target: TrackedWindow,
    family: RwLock<Vec<TrackedWindow>>,
    ready: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct Route {
    pub scope: Scope,
    shared: Arc<Shared>,
}
impl Route {
    /// Invalid, retired or foreign identity never reaches WASAPI. Duplicate and
    /// reordered older packets are discarded without replaying audio.
    pub(crate) fn push(&self, frame: PcmFrame) -> Result<bool> {
        let mut ingress = self
            .shared
            .ingress
            .lock()
            .map_err(|_| anyhow::anyhow!("microphone ingress poisoned"))?;
        if !ingress.admit(self.scope, &frame)? {
            return Ok(false);
        }
        if !self.native_allowed() {
            ingress.revoked = true;
            let _ = self.shared.output.stop();
            anyhow::bail!("microphone source lost native focus or lifetime");
        }
        // The same ingress lock serializes push with revoke. Playback::stop also
        // prevents an already cloned Route from queuing after this point.
        self.shared.output.push(&frame.pcm)?;
        Ok(true)
    }

    fn native_allowed(&self) -> bool {
        // Focus on the old Default desktop is insufficient during UAC/lock.
        // Reuse the existing read-only station/input-desktop admission check.
        if crate::broker_peer::ensure_default_desktop().is_err()
            || self.shared.target.validate().is_err()
        {
            return false;
        }
        // SAFETY: read-only query on this host's current input desktop.
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.0.is_null() {
            return false;
        }
        let Ok(family) = self.shared.family.read() else {
            return false;
        };
        if !family
            .iter()
            .any(|target| target.hwnd() == foreground && target.validate().is_ok())
        {
            return false;
        }
        let root = self.shared.target.hwnd();
        let mut current = foreground;
        for _ in 0..=16 {
            if current == root {
                return true;
            }
            // SAFETY: current is only read; an owner change cannot grant a window
            // outside the retained root chain merely because its PID matches.
            let Ok(owner) = (unsafe { GetWindow(current, GW_OWNER) }) else {
                return false;
            };
            if owner.0.is_null() || owner == current {
                return false;
            }
            current = owner;
        }
        false
    }

    fn revoke(&self) {
        if let Ok(mut ingress) = self.shared.ingress.lock() {
            ingress.revoked = true;
        }
        let _ = self.shared.output.stop();
    }

    fn live(&self) -> bool {
        self.shared
            .ingress
            .lock()
            .is_ok_and(|ingress| !ingress.revoked)
    }
}

struct Slot {
    route: Route,
    request: Option<RequestId>,
    stop_request: Option<RequestId>,
    thread: JoinHandle<Result<()>>,
}

pub(crate) enum Notice {
    Started {
        request: RequestId,
        route: Route,
    },
    Stopped {
        scope: Scope,
        start_request: Option<RequestId>,
        stop_request: Option<RequestId>,
        result: Result<()>,
    },
}

pub(crate) struct Microphone {
    slot: Option<Slot>,
    next: u64,
    wake: Arc<OwnedHandle>,
}
impl Microphone {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: new unnamed auto-reset event, retained by manager and worker.
        let raw = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: transfer the newly created owned handle exactly once.
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.0) });
        Ok(Self {
            slot: None,
            next: 1,
            wake,
        })
    }
    pub(crate) fn wait_handles(&self) -> Vec<HANDLE> {
        std::iter::once(HANDLE(self.wake.as_raw_handle()))
            .chain(self.slot.iter().map(|s| HANDLE(s.thread.as_raw_handle())))
            .collect()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.slot.is_none()
    }
    pub(crate) fn scope(&self) -> Option<Scope> {
        self.slot.as_ref().map(|slot| slot.route.scope)
    }

    pub(crate) fn start(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        target: TrackedWindow,
        family: Vec<TrackedWindow>,
        endpoint: String,
    ) -> Result<()> {
        ensure!(
            self.slot.is_none(),
            "previous virtual microphone has not stopped"
        );
        ensure!(
            !endpoint.is_empty() && endpoint.len() <= 2048 && !endpoint.contains('\0'),
            "invalid locally configured virtual endpoint"
        );
        ensure!(
            !family.is_empty()
                && family.len() <= 16
                && family.iter().any(|member| member.id() == target.id()),
            "invalid microphone APP family"
        );
        let generation = self.next;
        self.next = self
            .next
            .checked_add(1)
            .context("microphone generation exhausted")?;
        let route = Route {
            scope: Scope {
                connection,
                attachment,
                generation,
            },
            shared: Arc::new(Shared {
                output: Playback::new()?,
                ingress: Mutex::new(Ingress::default()),
                target,
                family: RwLock::new(family),
                ready: AtomicBool::new(false),
            }),
        };
        ensure!(
            route.native_allowed(),
            "microphone target is not foreground"
        );
        let worker_route = route.clone();
        let wake = self.wake.clone();
        let thread = std::thread::Builder::new()
            .name("virtual-microphone".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        let target = &worker_route.shared.target;
                        let process = crate::native::ProcessLease::open(target.snapshot()?.pid)?;
                        crate::audio::native::same_logon(process.handle())?;
                        target.validate()?;
                        ensure!(
                            process.alive() && worker_route.native_allowed(),
                            "microphone target changed during initialization"
                        );
                        worker_route
                            .shared
                            .output
                            .run(Endpoint::Explicit(endpoint), || {
                                if worker_route.live() && worker_route.native_allowed() {
                                    worker_route.shared.ready.store(true, Ordering::Release);
                                    // SAFETY: the worker retains this event through notification.
                                    let _ = unsafe { SetEvent(HANDLE(wake.as_raw_handle())) };
                                } else {
                                    worker_route.revoke();
                                }
                            })
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("virtual microphone worker panicked")));
                worker_route.revoke();
                result
            })?;
        self.slot = Some(Slot {
            route,
            request: Some(request),
            stop_request: None,
            thread,
        });
        Ok(())
    }

    pub(crate) fn stop(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        generation: u64,
    ) -> Result<()> {
        let slot = self.slot.as_mut().context("microphone route is retired")?;
        ensure!(
            slot.route.scope
                == (Scope {
                    connection,
                    attachment,
                    generation
                }),
            "microphone belongs to another attachment or generation"
        );
        ensure!(
            slot.stop_request.is_none(),
            "microphone stop already pending"
        );
        slot.stop_request = Some(request);
        slot.route.revoke();
        Ok(())
    }
    pub(crate) fn cancel_matching(&self, connection: Option<u64>, attachment: Option<u64>) {
        if let Some(slot) = &self.slot
            && connection.is_none_or(|c| c == slot.route.scope.connection)
            && attachment.is_none_or(|a| a == slot.route.scope.attachment)
        {
            slot.route.revoke();
        }
    }
    pub(crate) fn refresh(&self, family: Vec<TrackedWindow>) {
        if let Some(slot) = &self.slot {
            if let Ok(mut previous) = slot.route.shared.family.write() {
                *previous = family;
            }
            if !slot.route.native_allowed() {
                slot.route.revoke();
            }
        }
    }
    pub(crate) fn drain(&mut self) -> Vec<Notice> {
        let mut notices = Vec::new();
        if let Some(slot) = &mut self.slot {
            if slot.route.shared.ready.load(Ordering::Acquire)
                && slot.route.live()
                && let Some(request) = slot.request.take()
            {
                notices.push(Notice::Started {
                    request,
                    route: slot.route.clone(),
                });
            }
            if slot.thread.is_finished() {
                let slot = self.slot.take().expect("finished route retained");
                let result = slot
                    .thread
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("virtual microphone worker panicked")));
                notices.push(Notice::Stopped {
                    scope: slot.route.scope,
                    start_request: slot.request,
                    stop_request: slot.stop_request,
                    result,
                });
            }
        }
        notices
    }
}
impl Drop for Microphone {
    fn drop(&mut self) {
        self.cancel_matching(None, None);
    }
}

#[cfg(test)]
mod tests;
