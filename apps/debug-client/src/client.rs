use crate::{EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent, embedded::Startup};
use crate::{
    attachment_switch::SelectionTarget,
    commands::{self, Command, Request},
    core::{ClientCore, Effect},
    frame_queue::FrameQueue,
    hit_test::{HitTest, Input as PhysicalInput},
    input_gate::{hit_surface, in_view},
    input_state::{Pointer, PointerEffect},
    network::{self, Events, Incoming, Outgoing},
    video_view::VideoView,
    viewer::{self, Viewer},
    viewport::LocalViewport,
    viewport_state::{self, ViewportState},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_input::{Button, RawKey};
use anyremote_session::{Command as Control, InputCommand, ServerEvent, media::VideoHeader};
use anyremote_windows_graphics::{Device, DeviceKind, DevicePolicy};
use anyremote_windows_video::{DecoderBackend, DecoderOptions};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::{BufRead, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::mpsc;
use windows::Win32::{
    Foundation::WAIT_FAILED,
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        Threading::GetCurrentThreadId,
    },
    UI::{Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::*},
};

struct Arguments {
    address: SocketAddr,
    identity: PathBuf,
    software: bool,
    no_activate: bool,
    stdio: bool,
    audio: bool,
    attach: Option<u64>,
}

fn emit(value: Value) -> Result<()> {
    viewer::log(&serde_json::to_string(&value)?);
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer(&mut output, &value)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn arguments() -> Result<Option<Arguments>> {
    let mut args = std::env::args().skip(1);
    let first = args.next().context("usage: anyremote-debug-client --connect IP:PORT --identity client.json [--software] [--no-activate]; identities --directory NEW_DIR")?;
    if first == "identities" {
        ensure!(
            args.next().as_deref() == Some("--directory"),
            "expected --directory NEW_DIR"
        );
        let directory = PathBuf::from(args.next().context("missing identity directory")?);
        ensure!(args.next().is_none(), "unexpected identities argument");
        anyremote_session::generate_identity_pair(&directory)?;
        emit(
            json!({"event":"identities","server":directory.join("server.json"),"client":directory.join("client.json")}),
        )?;
        return Ok(None);
    }
    let mut all = std::iter::once(first).chain(args);
    let (mut address, mut identity, mut software, mut no_activate) = (None, None, false, false);
    let (mut stdio, mut attach, mut audio) = (false, None, false);
    while let Some(argument) = all.next() {
        match argument.as_str() {
            "--connect" => {
                address = Some(all.next().context("missing --connect address")?.parse()?)
            }
            "--identity" => {
                identity = Some(PathBuf::from(
                    all.next().context("missing --identity path")?,
                ))
            }
            "--software" => software = true,
            "--no-activate" => no_activate = true,
            "--stdio" => stdio = true,
            "--audio" => audio = true,
            "--attach" => attach = Some(all.next().context("missing --attach window ID")?.parse()?),
            _ => bail!("unknown argument {argument}"),
        }
    }
    Ok(Some(Arguments {
        address: address.context("--connect required")?,
        identity: identity.context("--identity required")?,
        software,
        no_activate,
        stdio,
        audio,
        attach,
    }))
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: run successfully initialized this same thread exactly once.
        unsafe {
            CoUninitialize();
        }
    }
}

struct Client {
    exchange: Option<exchange::Operation>,
    core: ClientCore,
    ime: crate::ime::Ime,
    view: ViewSlot,
    views: Views,
    audio: crate::playback::Output,
    microphone: crate::microphone::Microphone,
    wake: Arc<dyn Fn() + Send + Sync>,
    audio_enabled: bool,
    network: mpsc::Sender<Outgoing>,
    thread_id: u32,
    last_status: String,
    running: bool,
    observer: Option<Rc<dyn Fn(EmbeddedEvent)>>,
    defer_window_focus: bool,
    directory_dirty: bool,
    last_directory: Option<DirectoryState>,
    shown: Option<SelectionTarget>,
    desktop_picture: Option<(u64, u64)>,
    reported_attachment: Option<u64>,
    hit_test: Option<HitTest>,
    // Geometry at DOWN, before waiting for the remote hit result. The source
    // may take this press only after a matching offer on the same scene.
    hit_drag: Option<crate::viewer::SourceDrag>,
    source_drag: Option<crate::viewer::SourceDrag>,
    viewport: ViewportState,
    restoration: Option<viewport_state::Restoration>,
    drag: crate::drag::Drag,
    recovering_picture: bool,
    ime_unavailable: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DirectoryState {
    microphone_attachment: Option<u64>,
    microphone_enabled: bool,
    exchange_attachment: Option<u64>,
    session: Option<u64>,
    connection: Option<u64>,
    connected: bool,
    allowed: bool,
    mapped: Option<SelectionTarget>,
}

#[path = "client_views.rs"]
mod views;
use views::{ViewSlot, Views};

#[path = "client_exchange.rs"]
mod exchange;
#[path = "client_presentation.rs"]
mod presentation;

impl Client {
    fn sync_ime(&mut self) -> Result<()> {
        if self.observer.is_none() {
            return Ok(());
        }
        let authority = self
            .core
            .attached()
            .ok()
            .filter(|_| {
                self.core.remote_allowed() && (!self.core.is_desktop() || self.core.desktop_text)
            })
            .map(|attachment| (attachment, self.core.input.epoch()));
        let frame = self.view.video.header();
        let target = authority.and_then(|(attachment, keyboard_epoch)| {
            let frame = frame?;
            if !self.core.input.focused()
                || !self.core.input.synchronized()
                || self.core.input.arming()
                || self.hit_test.is_some()
                || !self.input_geometry_ready()
                || frame.attachment != attachment
            {
                return None;
            }
            let (window, desktop_revision) = if self.core.is_desktop() {
                let w = crate::ime::desktop_window(frame, &self.core.windows)?;
                (w.window_id, Some(w.geometry.input_revision))
            } else {
                (
                    frame
                        .mapping
                        .surfaces()
                        .iter()
                        .find(|surface| {
                            surface.foreground
                                && surface.enabled
                                && self.core.windows.iter().any(|w| {
                                    w.window_id == surface.window_id
                                        && w.foreground
                                        && w.enabled
                                        && w.visible
                                        && !w.minimized
                                        && w.role != anyremote_session::WindowRole::Menu
                                        && w.geometry.input_revision
                                            == surface.geometry.input_revision
                                })
                        })?
                        .window_id,
                    None,
                )
            };
            Some(crate::ime::Target {
                attachment,
                keyboard_epoch,
                window,
                desktop_revision,
            })
        });
        let placement = frame.and_then(|header| {
            self.view.viewer.ime_placement(
                header,
                self.ime.placement_in_image(header, &self.core.windows)?,
            )
        });
        if self.core.is_desktop() && placement.is_none() {
            self.ime.lost_placement();
        }
        if let Some(command) = self
            .ime
            .next(target, authority, frame.map(|h| h.mapping_id))
        {
            match self.core.text_request(0, command.clone(), Instant::now()) {
                Ok(wire) => self.ime.sent(wire, &command),
                Err(error) => {
                    self.ime.send_failed();
                    self.error(0, "remote_text", error)?;
                }
            }
        }
        let placement = self.ime.editor().and(placement);
        let desktop = self.core.is_desktop();
        let admitted = !desktop || (target.is_some() && placement.is_some());
        if desktop {
            crate::native_ime::physical_only(self.view.viewer.surface_hwnd(), !admitted);
        }
        crate::native_ime::sync(
            self.view.viewer.surface_hwnd(),
            self.ime.editor().filter(|_| admitted),
            self.ime.context().filter(|_| admitted),
            placement,
        );
        if self.ime_unavailable && self.ime.editor().is_some() {
            self.ime_unavailable = false;
            self.refresh_mapping_title()?;
        }
        Ok(())
    }
    fn emit(&self, value: Value) -> Result<()> {
        if self.observer.is_none() {
            emit(value)?;
        } else if value["event"] == "error" {
            let _ = writeln!(
                std::io::stderr().lock(),
                "Mapped viewer {}: {}",
                value["code"],
                value["message"]
            );
        }
        Ok(())
    }

    fn update_desktop(&mut self, refocus: bool) -> Result<()> {
        let Some(observer) = self.observer.clone() else {
            return Ok(());
        };
        let allowed = self.core.remote_allowed();
        let current = self
            .core
            .attachment
            .as_ref()
            .filter(|a| {
                allowed && self.view.attachment == Some(a.id) && !self.core.switching.busy()
            })
            .map(|a| SelectionTarget::from(a.target));
        let state = DirectoryState {
            microphone_attachment: crate::microphone::Microphone::attachment(&self.core),
            microphone_enabled: self.microphone.enabled(),
            exchange_attachment: self.core.exchange_attachment(),
            session: self.core.connection_id.and(self.core.session),
            connection: self.core.connection_id,
            connected: self.core.connected(),
            allowed,
            mapped: current,
        };
        if self.shown != current {
            // reconcile_views already released the departing HWND. A native
            // press that selected the incoming HWND still owns its capture.
            if self.view.selection_press.is_none() {
                self.cancel_pointer_gesture();
            }
            self.restoration = None;
            self.recovering_picture = false;
            self.ime_unavailable = false;
            self.desktop_picture = None;
            crate::native_ime::physical_only(
                self.view.viewer.surface_hwnd(),
                matches!(current, Some(SelectionTarget::Desktop(_))),
            );
        }
        if self.shown != current || refocus || self.directory_dirty {
            if let Some(window) = current
                .and_then(SelectionTarget::window)
                .and_then(|id| self.core.windows.iter().find(|w| w.window_id == id))
                .cloned()
            {
                self.view.viewer.sync_source_frame(&window)?;
                if self.core.window_mode_control {
                    self.view
                        .modes
                        .observe(window.mode, self.shown != current || refocus);
                }
                if let Some(target) = self.viewport_target() {
                    match viewport_state::open_step(
                        &window,
                        self.shown != current,
                        refocus,
                        self.restoration.as_ref(),
                    ) {
                        viewport_state::OpenStep::Restore => {
                            // Restore the minimized source without arming keyboard input.
                            self.view.picture.prepare();
                            self.view.layout = None;
                            self.cancel_pointer_gesture();
                            if self.shown == current {
                                self.core.release(Instant::now())?;
                            }
                            let wire = self.core.control(
                                0,
                                Control::Activate {
                                    attachment: target.attachment,
                                },
                                Instant::now(),
                            )?;
                            self.restoration = Some(viewport_state::Restoration {
                                target,
                                wire: Some(wire),
                                failed: false,
                            });
                        }
                        viewport_state::OpenStep::Configure => {
                            self.restoration = None;
                            if let Some(layout) = self.view.layout.filter(|layout| {
                                layout.matches(
                                    target,
                                    self.view.viewer.local_viewport(target.attachment),
                                    &window,
                                    self.view.video.header(),
                                )
                            }) {
                                self.viewport.wait_for(layout.floor);
                                self.reported_attachment = Some(target.attachment);
                                if let Some(frame) = self.view.video.header()
                                    && self.view.picture.reuse(layout.floor, frame)
                                    && self.defer_window_focus
                                {
                                    self.view.viewer.show_background_if_hidden();
                                }
                                self.resume_viewport()?;
                            } else if self.view.configured {
                                self.view.picture.prepare();
                                self.view.viewer.retry_viewport(target.attachment);
                            } else {
                                self.view.picture.prepare();
                                self.view
                                    .viewer
                                    .configure_mapping(target.attachment, &window)
                                    .inspect_err(|error| {
                                        self.view.picture.fail(&error.to_string())
                                    })?;
                                self.view.configured = true;
                            }
                        }
                        viewport_state::OpenStep::Wait => {
                            if refocus
                                && self.restoration.is_none()
                                && (self.viewport.failed() || self.view.picture.can_retry())
                            {
                                self.view.picture.prepare();
                                self.view.viewer.retry_viewport(target.attachment);
                            }
                        }
                    }
                }
                self.update_mapping_title(&window)?;
                if self.shown != current || refocus {
                    observer(EmbeddedEvent::Presenting {
                        app_id: window.app_id,
                        window_id: window.window_id,
                        hwnd: self.view.viewer.hwnd().0 as isize,
                    });
                    self.show_selected();
                }
            } else if let Some(display) = current
                .and_then(SelectionTarget::display)
                .and_then(|id| self.core.displays.iter().find(|d| d.display_id == id))
            {
                if self.shown != current && !self.view.configured {
                    self.view
                        .viewer
                        .configure_desktop(display)
                        .inspect_err(|error| self.view.picture.fail(&error.to_string()))?;
                    self.view.configured = true;
                }
                // A topology notification can follow the actual presentation.
                let ready = self
                    .view
                    .picture
                    .display(display, self.view.video.header(), false);
                self.picture_title(&format!("远程桌面 · {}", display.name))?;
                if self.shown != current || refocus {
                    observer(EmbeddedEvent::PresentingDisplay {
                        display_id: display.display_id,
                        hwnd: self.view.viewer.hwnd().0 as isize,
                    });
                    self.show_selected();
                }
                if ready && self.defer_window_focus {
                    self.view.viewer.show_background_if_hidden();
                }
            } else if self.shown.is_some() {
                self.view.viewer.hide_mapping();
            }
            self.shown = current;
        }
        if self.last_directory != Some(state) || self.directory_dirty {
            observer(EmbeddedEvent::Directory(Box::new(EmbeddedDirectory {
                input_desktop: self.core.input_desktop,
                desktop_ready_revision: self.core.desktop_ready_revision,
                launchers: self.core.launchers.clone(),
                launcher_icons: self.core.launcher_icons,
                app_search: self.core.app_search,
                launch_by_path: self.core.launch_by_path,
                windows_session: self.core.windows_session().cloned(),
                attachments: self.core.retained.values().cloned().collect(),
                selected_attachment: self
                    .core
                    .attachment
                    .as_ref()
                    .filter(|_| allowed)
                    .map(|a| a.id),
                session_id: state.session,
                connection_id: state.connection,
                connected: state.connected,
                remote_allowed: allowed,
                apps: self.core.apps.clone(),
                windows: self.core.windows.clone(),
                displays: self.core.displays.clone(),
                mapped_window: current.and_then(SelectionTarget::window),
                mapped_display: current.and_then(SelectionTarget::display),
                exchange_attachment: state.exchange_attachment,
                microphone_attachment: state.microphone_attachment,
                microphone_enabled: state.microphone_enabled,
            })));
            self.last_directory = Some(state);
            self.directory_dirty = false;
        }
        Ok(())
    }

    fn update_mapping_title(&self, window: &anyremote_session::WindowInfo) -> Result<()> {
        if let Some(restore) = &self.restoration {
            let status = if restore.failed {
                "远端窗口未还原"
            } else {
                "正在等待远端窗口还原"
            };
            return self
                .view
                .viewer
                .title(&format!("{} · {status}", window.title));
        }
        if self.viewport.failed() {
            return self
                .view
                .viewer
                .title(&format!("{} · 远端布局未确认", window.title));
        }
        self.picture_title(&window.title)
    }

    fn picture_title(&self, title: &str) -> Result<()> {
        let attachment = self.core.attachment.as_ref().map(|a| a.id);
        if self.recovering_picture {
            self.view
                .viewer
                .title(&format!("{title} · 画面中断，等待恢复"))
        } else if self.reported_attachment != attachment || !self.input_geometry_ready() {
            self.view.viewer.title(&format!("{title} · 正在等待画面"))
        } else if self.ime_unavailable {
            self.view
                .viewer
                .title(&format!("{title} · 此处暂不能使用输入法"))
        } else {
            self.view.viewer.title(title)
        }
    }

    fn refresh_mapping_title(&self) -> Result<()> {
        if let Some(window) = self
            .shown
            .and_then(SelectionTarget::window)
            .and_then(|id| self.core.windows.iter().find(|w| w.window_id == id))
        {
            self.update_mapping_title(window)?;
        } else if let Some(display) = self
            .shown
            .and_then(SelectionTarget::display)
            .and_then(|id| self.core.displays.iter().find(|d| d.display_id == id))
        {
            self.picture_title(&format!("远程桌面 · {}", display.name))?;
        }
        Ok(())
    }

    fn picture_error(&mut self) -> Result<()> {
        if self.shown.is_some() && !self.recovering_picture {
            self.recovering_picture = true;
            self.refresh_mapping_title()?;
        }
        Ok(())
    }

    fn select_mapping(&mut self, id: u64, connection: u64, intent: EmbeddedIntent) -> Result<()> {
        ensure!(
            self.core.connected() && self.core.connection_id == Some(connection),
            "remote connection changed"
        );
        let target = intent.resolve(
            self.core.attachment.as_ref().map(|a| a.target.into()),
            self.core.switching.busy(),
            &self.core.windows,
            &self.core.displays,
        )?;
        self.core.select_target(id, target, Instant::now())
    }
    fn send(&mut self, outgoing: Outgoing) -> Result<()> {
        if let Err(error) = self.network.try_send(outgoing) {
            self.running = false;
            bail!("network command queue unavailable; connection will close: {error}");
        }
        Ok(())
    }
    fn error(&self, id: u64, code: &str, error: impl std::fmt::Display) -> Result<()> {
        self.emit(json!({"event":"error","id":id,"code":code,"message":error.to_string()}))
    }
    fn apply_effects(&mut self) -> Result<()> {
        self.microphone
            .tick(&mut self.core, &self.network, &self.wake)?;
        for (id, result) in self.microphone.replies() {
            self.microphone_reply(id, result)?;
        }
        if self.audio_enabled {
            self.audio.sync(&mut self.core)?;
        }
        self.reconcile_exchange()?;
        let effects = self.core.take_effects();
        let catalog_changed = effects
            .iter()
            .any(|effect| matches!(effect, Effect::WindowsChanged));
        let prepare = self
            .reconcile_views(catalog_changed)
            .and_then(|selected_changed| {
                if self.observer.is_some() {
                    self.directory_dirty |= catalog_changed;
                    self.update_desktop(
                        selected_changed
                            || effects.iter().any(|e| {
                                matches!(e, Effect::SelectWindow(_) | Effect::SelectDisplay(_))
                            }),
                    )?;
                }
                Ok(selected_changed)
            });
        if let Err(error) = &prepare
            && let Some(observer) = &self.observer
        {
            // Local HWND/graphics setup can fail before even the first Directory
            // binds the attachment to the caller. Answer its exact pending ID.
            for effect in &effects {
                if let Effect::SelectionResult(id, Ok(())) = effect
                    && *id != 0
                {
                    observer(EmbeddedEvent::Reply {
                        id: *id,
                        result: Err(format!("本地映射窗口初始化失败：{error:#}")),
                    });
                }
            }
        }
        let selected_changed = prepare?;
        for effect in effects {
            match effect {
                Effect::WindowAttention {
                    connection_id,
                    window_id,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::WindowAttention {
                            connection_id,
                            window_id,
                        });
                    }
                }
                Effect::AppLaunched {
                    id,
                    connection_id,
                    app,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::AppLaunched {
                            id,
                            connection_id,
                            app,
                        });
                    }
                }
                Effect::AppExited {
                    connection_id,
                    app_id,
                    exit_code,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::AppExited {
                            connection_id,
                            app_id,
                            exit_code,
                        });
                    }
                }
                Effect::ApplicationSearchResults {
                    id,
                    connection_id,
                    applications,
                    truncated,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::ApplicationSearchResults {
                            id,
                            connection_id,
                            applications,
                            truncated,
                        });
                    }
                }
                Effect::LauncherIcon {
                    id,
                    connection_id,
                    launcher_id,
                    icon,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::LauncherIcon {
                            id,
                            connection_id,
                            launcher_id,
                            icon,
                        });
                    }
                }
                Effect::WindowAsset {
                    id,
                    connection_id,
                    window_id,
                    asset,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::WindowAsset {
                            id,
                            connection_id,
                            window_id,
                            asset,
                        });
                    }
                }
                Effect::WindowAssetChanged {
                    connection_id,
                    window_id,
                    kind,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::WindowAssetChanged {
                            connection_id,
                            window_id,
                            kind,
                        });
                    }
                }
                Effect::SelectionResult(id, result) => {
                    if id != 0
                        && let Some(observer) = self.observer.clone()
                    {
                        observer(EmbeddedEvent::Reply { id, result });
                    }
                }
                Effect::Control(request) => self.send(Outgoing::Control(request))?,
                Effect::Input(request) => self.send(Outgoing::Input(request))?,
                Effect::Connect(id) => self.send(Outgoing::Connect(id))?,
                Effect::Disconnect(id) => self.send(Outgoing::Disconnect(id))?,
                Effect::ClearVideo { .. } if self.observer.is_some() => {}
                Effect::ClearVideo { queue } => {
                    self.viewport = ViewportState::default();
                    self.view.video.clear(queue && !selected_changed)?;
                    self.view.viewer.clear_surface();
                }
                Effect::SelectWindow(window) => self
                    .view
                    .viewer
                    .select_view(SelectionTarget::Window(window)),
                Effect::SelectDisplay(display) => self
                    .view
                    .viewer
                    .select_view(SelectionTarget::Desktop(display)),
                Effect::WindowsChanged if self.observer.is_some() => {}
                Effect::WindowsChanged => self.view.viewer.set_views(
                    crate::window_catalog::rows(&self.core.windows)
                        .into_iter()
                        .map(|(id, label)| (SelectionTarget::Window(id), label))
                        .chain(self.core.displays.iter().map(|display| {
                            (
                                SelectionTarget::Desktop(display.display_id),
                                format!(
                                    "Desktop · {} · {}×{}",
                                    display.name,
                                    i64::from(display.bounds[2]) - i64::from(display.bounds[0]),
                                    i64::from(display.bounds[3]) - i64::from(display.bounds[1])
                                ),
                            )
                        }))
                        .collect(),
                ),
                Effect::Log(value) => self.emit(value)?,
            }
        }
        let update = self.view.video.take_update();
        self.apply_video(update)
    }
    fn apply_video(&mut self, update: crate::video_view::VideoUpdate) -> Result<()> {
        if update.decode_failed {
            self.picture_error()?;
        }
        for event in update.events {
            self.emit(event)?;
        }
        if update.presented {
            self.view.viewer.surface_presented();
            if let Some(display) = self
                .core
                .attachment
                .as_ref()
                .filter(|a| {
                    self.core.remote_allowed()
                        && self.core.connection_id == Some(a.connection_id)
                        && self.view.attachment == Some(a.id)
                        && !self.core.switching.busy()
                })
                .and_then(|a| SelectionTarget::from(a.target).display())
                .and_then(|id| self.core.displays.iter().find(|d| d.display_id == id))
                && self
                    .view
                    .picture
                    .display(display, self.view.video.header(), true)
                && self.defer_window_focus
            {
                self.view.viewer.show_background_if_hidden();
            }
            self.follow_source_drag();
            self.resume_viewport()?;
            if self.observer.is_some()
                && let Some(header) = self.view.video.header()
                && self.reported_attachment != Some(header.attachment)
            {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Mapped viewer presented attachment {}: {}x{} (mapping {})",
                    header.attachment,
                    header.size[0],
                    header.size[1],
                    header.mapping_id
                );
                self.reported_attachment = Some(header.attachment);
                self.refresh_mapping_title()?;
            }
            if self.recovering_picture {
                self.recovering_picture = false;
                self.refresh_mapping_title()?;
            }
        }
        if update.keyframe
            && !self.core.switching.busy()
            && let Some(attachment) = &self.core.attachment
        {
            self.core.control(
                0,
                Control::RequestKeyframe {
                    attachment: attachment.id,
                },
                Instant::now(),
            )?;
        }
        Ok(())
    }
    fn activate(&mut self, id: u64) -> Result<()> {
        if !self.input_geometry_ready() {
            ensure!(id == 0, "waiting for the new viewport to be presented");
            return Ok(());
        }
        if self.core.is_desktop() {
            let header = self
                .view
                .video
                .header()
                .context("desktop focus requires a presented frame")?;
            return self.core.focus_desktop(id, header, Instant::now());
        }
        self.core.activate(
            id,
            self.view.video.header().map_or(0, |h| h.mapping_id),
            Instant::now(),
        )
    }
    fn input_geometry_ready(&self) -> bool {
        if self.core.input_view_changing() {
            return false;
        }
        if self.core.is_desktop() {
            return self.current_desktop_picture().is_some();
        }
        self.restoration.is_none()
            && !self.view.modes.blocks_input()
            && self
                .viewport
                .permits(self.view.video.header(), self.observer.is_some())
    }

    fn current_desktop_picture(&self) -> Option<(u64, u64)> {
        crate::embedded::desktop_picture(
            self.core.attachment.as_ref()?,
            self.view.video.header(),
            &self.core.displays,
        )
    }

    fn viewport_target(&self) -> Option<viewport_state::Target> {
        let attachment = self.core.attachment.as_ref()?;
        (self.core.remote_allowed() && !self.core.switching.busy()).then_some(
            viewport_state::Target {
                attachment: attachment.id,
                root: attachment.target.window_id()?,
            },
        )
    }

    fn restore_reply(&mut self, event: &ServerEvent) {
        let Some(restore) = self.restoration.as_mut() else {
            return;
        };
        if restore.wire.is_none() || event.request_id().map(|id| id.get()) != restore.wire {
            return;
        }
        restore.wire = None;
        match event {
            ServerEvent::Activation {
                attachment, window, ..
            } if *attachment == restore.target.attachment
                && window.window_id == restore.target.root =>
            {
                self.core.update_window(window);
            }
            _ => {
                restore.failed = true;
                self.view.picture.fail(match event {
                    ServerEvent::Error { error, .. } => &error.message,
                    _ => "远端窗口未能从最小化状态还原。",
                });
                self.directory_dirty = true;
            }
        }
    }

    fn set_viewport(&mut self, id: u64, local: LocalViewport) -> Result<()> {
        ensure!(
            local.dpi != 0 && u16::try_from(local.dpi).is_ok(),
            "invalid viewport DPI"
        );
        let target = self
            .viewport_target()
            .context("viewport requires an authorized window attachment")?;
        let size = local.size.map(|v| v.clamp(64, 8192));
        let command = Control::SetWindowViewport {
            attachment: target.attachment,
            size,
            dpi: local.dpi,
        };
        if self.viewport.pending.is_some() {
            ensure!(id == 0, "another viewport command is in flight");
            self.viewport.queue(local);
            return Ok(());
        }
        let now = Instant::now();
        if !self.viewport.blocked() {
            self.cancel_pointer_gesture();
            if self.observer.is_some() {
                crate::native_ime::sync(self.view.viewer.surface_hwnd(), None, None, None);
            }
            self.core.release(now)?;
        }
        let wire = self.core.control(id, command, now)?;
        self.view.picture.sent(wire);
        self.view.layout = None;
        self.view.parked_presentation = self.viewport.sent(viewport_state::Pending {
            wire,
            target,
            viewport: local,
        });
        self.refresh_mapping_title()?;
        Ok(())
    }

    fn viewport_reply(&mut self, event: &ServerEvent) -> Result<()> {
        let Some(wire) = event.request_id() else {
            return Ok(());
        };
        let active = match self.viewport.replied(wire.get()) {
            Some(pending) if self.viewport_target() == Some(pending.0.target) => Some(pending),
            Some(_) => {
                self.viewport = ViewportState::default();
                None
            }
            None => None,
        };
        let Some((request, follow)) = active else {
            // Selection resets the active input handshake. A real resize
            // request and its media floor still belong to the original HWND,
            // even if the user has already selected it and left it again.
            if self.observer.is_some() {
                self.view.parked_presentation.parked_reply(event);
                self.views.parked_viewport_reply(event);
            }
            return Ok(());
        };
        if let ServerEvent::WindowViewport {
            attachment,
            size,
            monitor_dpi,
            window_dpi,
            mode,
            min_mapping_id,
            ..
        } = event
            && *attachment == request.target.attachment
        {
            let floor = viewport_state::FrameFloor {
                target: request.target,
                mapping: *min_mapping_id,
            };
            self.view.parked_presentation = self.viewport.wait_for(floor);
            // Adjusted and Preserved return pixels at the source monitor's
            // scale. Keep the local viewport and map input through its crop.
            if follow.is_none()
                && !self.view.modes.blocks_input()
                && self.observer.is_some()
                && (*mode == anyremote_session::WindowViewportMode::Adapted
                    || self.view.viewer.fixed_source_size())
            {
                self.view.viewer.accept_native_size(
                    *attachment,
                    request.viewport,
                    crate::viewport::scale(*size, request.viewport.dpi, *monitor_dpi),
                )?;
            }
            if self.observer.is_some() && follow.is_none() && !self.view.modes.blocks_input() {
                self.view.layout = Some(viewport_state::ConfirmedLayout {
                    floor,
                    local: request.viewport,
                    source_size: *size,
                    window_dpi: *window_dpi,
                    monitor_dpi: *monitor_dpi,
                });
            }
            if self.observer.is_some() {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Mapped viewport {attachment}: requested {}x{} @ {} DPI, applied {}x{}, APP {window_dpi} DPI, monitor {monitor_dpi} DPI ({mode:?}), first mapping {min_mapping_id}",
                    request.viewport.size[0],
                    request.viewport.size[1],
                    request.viewport.dpi,
                    size[0],
                    size[1]
                );
            }
            self.emit(json!({"event":"viewport_applied","attachment":attachment,"size":size,"requested_size":request.viewport.size,"requested_dpi":request.viewport.dpi,"window_dpi":window_dpi,"monitor_dpi":monitor_dpi,"mode":mode,"min_mapping_id":min_mapping_id}))?;
        } else {
            self.viewport.rejected();
            self.view.parked_presentation = viewport_state::Presentation::Wait;
            self.refresh_mapping_title()?;
        }
        if let Some(latest) = follow
            && !self.view.modes.blocks_input()
        {
            return self.set_viewport(0, latest);
        }
        // A fresh picture can arrive on the media channel before the control ACK.
        self.resume_viewport()
    }

    fn resume_viewport(&mut self) -> Result<()> {
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        if !self.viewport.presented(header) {
            return Ok(());
        }
        if self.view.picture.presented(header) && self.defer_window_focus {
            self.view.viewer.show_background_if_hidden();
        }
        self.emit(json!({"event":"viewport_presented","attachment":header.attachment,"mapping_id":header.mapping_id,"size":header.size}))?;
        self.refresh_mapping_title()?;
        if self.observer.is_some()
            && self.view.viewer.has_input_focus()
            && self.core.input.focused()
            && !self.view.modes.blocks_input()
        {
            self.activate(0)?;
        }
        Ok(())
    }

    fn begin_click(
        &mut self,
        id: u64,
        point: [i32; 2],
        button: anyremote_input::Button,
    ) -> Result<()> {
        ensure!(
            self.input_geometry_ready(),
            "waiting for the new viewport to be presented"
        );
        self.core.attached()?;
        let header = self
            .view
            .video
            .header()
            .context("no displayed frame mapping")?;
        ensure!(
            in_view(point, header.size, &header.mapping),
            "click outside the remote input region"
        );
        self.core
            .begin_click(id, header, point, button, Instant::now())?;
        Ok(())
    }
    fn key(&mut self, id: u64, raw: RawKey, forwarding: bool) -> Result<()> {
        let forwarding = forwarding
            && self.input_geometry_ready()
            && self.core.remote_allowed()
            && self.core.attachment.is_some()
            && !self.core.switching.busy()
            && !self.core.input.arming();
        match self.core.input.observe(id, raw, forwarding) {
            Ok(true) => self.core.flush_keys(Instant::now()),
            Ok(false) => {
                if id != 0 {
                    self.emit(
                        json!({"event":"input_ignored","id":id,"synchronized":self.core.input.synchronized(),"epoch":self.core.input.epoch()}),
                    )?;
                }
                Ok(())
            }
            Err(error) => {
                self.core.release(Instant::now())?;
                Err(error)
            }
        }
    }
    fn pointer_context(&self, point: [i32; 2], release: bool) -> Result<u64> {
        ensure!(
            self.input_geometry_ready(),
            "waiting for the new viewport to be presented"
        );
        let attachment = self.core.attached()?;
        ensure!(
            self.core.input.synchronized(),
            "input reset not acknowledged"
        );
        ensure!(
            release || !self.core.input.arming(),
            "input is waiting for a fresh presented mapping"
        );
        let header = self
            .view
            .video
            .header()
            .context("no displayed frame mapping")?;
        ensure!(
            header.attachment == attachment,
            "displayed frame belongs to another attachment"
        );
        ensure!(
            release || in_view(point, header.size, &header.mapping),
            "point outside the remote input region"
        );
        Ok(header.mapping_id)
    }
    fn pointer(&mut self, id: u64, pointer: Pointer) -> Result<()> {
        let (point, release) = match pointer {
            Pointer::Move(p) | Pointer::Wheel { point: p, .. } => (p, false),
            Pointer::Button { point, down, .. } => (point, !down),
        };
        let mapping = self.pointer_context(point, release)?;
        if let Some(command) = self.core.input.pointer(mapping, pointer) {
            self.core.send_input(vec![id], command, Instant::now())?;
        } else if id != 0 {
            self.emit(json!({"event":"input_ignored","id":id,"epoch":self.core.input.epoch()}))?;
        }
        Ok(())
    }
    /// JSON and toolbar/list intents enter this same dispatcher. Local focus is
    /// deliberately a separate native intent; Focus requests remote activation.
    fn command(&mut self, Request { id, command }: Request) -> Result<()> {
        ensure!(
            !self.core.duplicate(id)
                && (id == 0 || self.view.video.sample_id() != Some(id))
                && !self.exchange.as_ref().is_some_and(|e| e.id == id)
                && !self.microphone.pending(id),
            "duplicate pending command id"
        );
        if matches!(
            command,
            Command::Inputreset
                | Command::TextOpen { .. }
                | Command::TextApply { .. }
                | Command::Resize { .. }
        ) {
            ensure!(
                self.input_geometry_ready(),
                "waiting for the new viewport to be presented"
            );
        }
        let now = Instant::now();
        match command {
            Command::Microphone { enabled } => {
                let connection = self.core.connection_id.context("disconnected")?;
                let attachment = crate::microphone::Microphone::attachment(&self.core)
                    .context("microphone is unavailable")?;
                self.microphone
                    .set(&mut self.core, id, connection, attachment, enabled)?;
            }
            Command::PushClipboard | Command::PullClipboard => {
                let connection = self.core.connection_id.context("disconnected")?;
                let attachment = self
                    .core
                    .exchange_attachment()
                    .context("clipboard exchange is not authorized")?;
                let action = if matches!(command, Command::PushClipboard) {
                    crate::EmbeddedExchange::PushClipboard
                } else {
                    crate::EmbeddedExchange::PullClipboard
                };
                self.start_exchange(id, connection, attachment, action)?;
            }
            Command::CancelExchange { operation } => {
                let connection = self.core.connection_id.context("disconnected")?;
                let attachment = self
                    .core
                    .exchange_attachment()
                    .context("clipboard exchange is not authorized")?;
                ensure!(
                    self.exchange
                        .as_ref()
                        .is_some_and(|e| e.matches(operation, connection, attachment)),
                    "exchange is no longer active"
                );
                self.cancel_exchange(operation, connection, attachment);
                self.emit(
                    json!({"event":"exchange_cancel_requested","id":id,"operation":operation}),
                )?;
            }
            Command::Launchers => {
                self.core.control(id, Control::ListLaunchers, now)?;
            }
            Command::Apps => {
                self.core.control(id, Control::ListApps, now)?;
            }
            Command::Launch { launcher_id } => {
                self.core
                    .control(id, Control::LaunchApp { launcher_id }, now)?;
            }
            Command::CloseApp { app_id } => {
                self.core.control(id, Control::CloseApp { app_id }, now)?;
            }
            Command::WindowsSession => {
                self.core.control(id, Control::WindowsSessionStatus, now)?;
            }
            Command::ReturnLocal { expected_revision } => {
                self.core.return_local(id, expected_revision, now)?;
            }
            Command::List => {
                self.core.control(id, Control::ListWindows, now)?;
                self.core.control(0, Control::ListDisplays, now)?;
            }
            Command::Asset { window_id, kind } => {
                self.core
                    .control(id, Control::ReadWindowAsset { window_id, kind }, now)?;
            }
            Command::Displays => {
                self.core.control(id, Control::ListDisplays, now)?;
            }
            Command::Desktop { display_id } => self.core.select_desktop(id, display_id, now)?,
            Command::Attach { window_id } => self.core.select(id, Some(window_id), now)?,
            Command::OpenView {
                connection,
                window_id,
            } => self.core.request_view(
                id,
                connection,
                crate::core::ViewAction::OpenWindow(window_id),
                now,
            )?,
            Command::SelectView {
                connection,
                attachment,
            } => self.core.request_view(
                id,
                connection,
                crate::core::ViewAction::Select(attachment),
                now,
            )?,
            Command::CloseView {
                connection,
                attachment,
            } => self.core.request_view(
                id,
                connection,
                crate::core::ViewAction::Close(attachment),
                now,
            )?,
            Command::Detach => self.core.select(id, None, now)?,
            Command::Focus => self.activate(id)?,
            Command::Viewport { size, dpi } => {
                ensure!(
                    size.into_iter().all(|x| (64..=8192).contains(&x)),
                    "invalid physical viewport size"
                );
                self.set_viewport(id, LocalViewport { size, dpi })?;
            }
            Command::BeginClick { point, button } => self.begin_click(id, point, button.into())?,
            Command::Resize { size } => {
                ensure!(
                    size.into_iter().all(|n| n > 0 && n <= 16384),
                    "invalid remote client size"
                );
                self.core.control(
                    id,
                    Control::Resize {
                        attachment: self.core.attached()?,
                        size,
                    },
                    now,
                )?;
            }
            Command::Keyframe => {
                self.core.control(
                    id,
                    Control::RequestKeyframe {
                        attachment: self.core.attached()?,
                    },
                    now,
                )?;
            }
            Command::State => {
                let queue = self.view.frames.lock().expect("frame queue poisoned");
                self.emit(
                    json!({"event":"state","id":id,"connected":self.core.connected(),"attachment":self.core.attachment,
                    "switching":self.core.switching.busy(),"switching_to":self.core.switching.desired().and_then(|s|s.target),
                    "epoch":self.core.input.epoch(),"synchronized":self.core.input.synchronized(),"arming":self.core.input.arming(),"viewport_pending":!self.input_geometry_ready(),"frame":self.view.video.header(),"windows":self.core.windows,
                    "displays":self.core.displays,"apps":self.core.apps,"launchers":self.core.launchers,"windows_session":self.core.windows_session(),"remote_allowed":self.core.remote_allowed(),"audio":self.audio.diagnostic(),
                    "microphone_attachment":crate::microphone::Microphone::attachment(&self.core),"microphone_enabled":self.microphone.enabled(),
                    "queued":queue.len(),"dropped":queue.dropped(),"pending":self.core.pending_count(),"focused":self.core.input.focused()}),
                )?;
                drop(queue);
                if self.core.connected() {
                    self.core.control(id, Control::Status, now)?;
                }
            }
            Command::Inputreset => {
                if self.core.is_desktop() {
                    self.activate(id)?;
                } else {
                    self.core.reset_input(id, now)?;
                }
            }
            Command::Release => self.core.release_input(id, now)?,
            Command::TextOpen { window_id } => {
                let command = if self.core.is_desktop() {
                    ensure!(
                        self.core.desktop_text && self.input_geometry_ready(),
                        "desktop text requires a supported, current display mapping"
                    );
                    let frame = self
                        .view
                        .video
                        .header()
                        .context("desktop text requires a presented frame")?;
                    let window = crate::ime::desktop_window(frame, &self.core.windows)
                        .filter(|w| w.window_id == window_id)
                        .context("requested APP must be foreground on this display")?;
                    anyremote_session::TextCommand::OpenDesktop {
                        window_id,
                        mapping_id: frame.mapping_id,
                        input_revision: window.geometry.input_revision,
                    }
                } else {
                    anyremote_session::TextCommand::Open { window_id }
                };
                self.core.text(id, command, now)?
            }
            Command::TextSnapshot { generation } => self.core.text(
                id,
                anyremote_session::TextCommand::Snapshot { generation },
                now,
            )?,
            Command::TextApply {
                generation,
                operation,
            } => self.core.text(
                id,
                anyremote_session::TextCommand::Apply {
                    generation,
                    operation,
                },
                now,
            )?,
            Command::TextClose { generation } => self.core.text(
                id,
                anyremote_session::TextCommand::Close { generation },
                now,
            )?,
            Command::Disconnect => self.core.disconnect(id)?,
            Command::Reconnect => self.core.connect(id)?,
            Command::Quit => {
                self.emit(json!({"event":"quit","id":id}))?;
                self.running = false;
            }
            Command::Key {
                message,
                virtual_key,
                lparam,
            } => self.key(
                id,
                RawKey::from_win32_message(message, virtual_key, lparam.try_into()?)?,
                true,
            )?,
            Command::Pointer { point } => self.pointer(id, Pointer::Move(point))?,
            Command::Button {
                point,
                button,
                down,
            } => self.pointer(
                id,
                Pointer::Button {
                    point,
                    button: button.into(),
                    down,
                },
            )?,
            Command::Wheel {
                point,
                delta,
                horizontal,
            } => self.pointer(
                id,
                Pointer::Wheel {
                    point,
                    delta,
                    horizontal,
                },
            )?,
            Command::View { size } => {
                self.view.viewer.resize(size)?;
                self.emit(json!({"event":"view","id":id,"size":self.view.viewer.size()?}))?;
            }
            Command::Sample { points } => self.view.video.sample_decoded(id, &points)?,
            Command::SamplePresented { points } => {
                self.view
                    .video
                    .start_sample(id, points, &self.view.viewer, self.thread_id)?
            }
        }
        Ok(())
    }
    fn microphone_reply(&self, id: u64, result: Result<(), String>) -> Result<()> {
        if let Some(observer) = &self.observer {
            observer(EmbeddedEvent::Reply { id, result });
            return Ok(());
        }
        match result {
            Ok(()) => self.emit(json!({"event":"microphone_done","id":id})),
            Err(error) => self.error(id, "microphone", error),
        }
    }
    fn incoming(&mut self, incoming: Incoming) -> Result<()> {
        if matches!(
            &incoming,
            Incoming::View { .. } | Incoming::Select { .. } | Incoming::DesktopAction { .. }
        ) {
            self.views.resume = Default::default();
            self.forget_selection_presses();
        }
        match incoming {
            Incoming::FocusPresented {
                id,
                session_id,
                connection_id,
                target,
                attachment,
                generation,
                focus,
            } => {
                let ready = self.core.remote_allowed()
                    && session_id.is_none_or(|s| self.core.session == Some(s))
                    && self.core.connection_id == Some(connection_id)
                    && self.core.attachment.as_ref().is_some_and(|a| {
                        a.id == attachment
                            && a.connection_id == connection_id
                            && SelectionTarget::from(a.target) == target
                    })
                    && self.view.attachment == Some(attachment)
                    && self.view.picture.ready_generation() == Some(generation)
                    && (target.window().is_some()
                        || (!self.core.switching.busy()
                            && !self.core.input_view_changing()
                            && self
                                .view
                                .picture
                                .ready_display(self.current_desktop_picture())));
                let anchor = match &focus {
                    crate::embedded::FocusAction::Display(display) => Some(display.anchor),
                    crate::embedded::FocusAction::Window(_) => None,
                };
                let result = focus
                    .activate(ready, self.view.viewer.hwnd().0 as isize)
                    .and_then(|activate| {
                        if activate {
                            if let Some(anchor) = anchor {
                                self.view
                                    .viewer
                                    .enter_desktop_fullscreen(anchor)
                                    .map_err(|e| format!("无法全屏显示远程桌面：{e}"))?;
                            }
                            self.view.viewer.show_mapping();
                        }
                        Ok(())
                    });
                if let Some(observer) = &self.observer {
                    observer(EmbeddedEvent::Reply { id, result });
                }
            }
            Incoming::Microphone {
                id,
                connection_id,
                attachment,
                enabled,
            } => {
                if let Err(error) =
                    self.microphone
                        .set(&mut self.core, id, connection_id, attachment, enabled)
                {
                    self.microphone_reply(id, Err(error.to_string()))?;
                }
            }
            Incoming::Exchange {
                id,
                connection_id,
                attachment,
                action,
            } => {
                if let Err(error) = self.start_exchange(id, connection_id, attachment, action) {
                    self.exchange_reply(id, Err(error.to_string()))?;
                }
            }
            Incoming::CancelExchange {
                id,
                connection_id,
                attachment,
            } => self.cancel_exchange(id, connection_id, attachment),
            Incoming::ExchangeFinished {
                id,
                connection_id,
                attachment,
                result,
            } => {
                if self
                    .exchange
                    .as_ref()
                    .is_some_and(|e| e.matches(id, connection_id, attachment))
                {
                    self.exchange.take();
                    self.exchange_reply(id, result)?;
                }
            }
            Incoming::View {
                id,
                connection_id,
                action,
            } => {
                if let Err(error) =
                    self.core
                        .request_view(id, connection_id, action, Instant::now())
                    && let Some(observer) = &self.observer
                {
                    observer(EmbeddedEvent::Reply {
                        id,
                        result: Err(error.to_string()),
                    });
                }
            }
            Incoming::DesktopAction {
                id,
                connection_id,
                action,
            } => {
                if let Err(error) =
                    self.core
                        .desktop_action(id, connection_id, action, Instant::now())
                    && let Some(observer) = &self.observer
                {
                    observer(EmbeddedEvent::Reply {
                        id,
                        result: Err(error.to_string()),
                    });
                }
            }
            Incoming::CatalogRead {
                id,
                connection_id,
                command,
            } => {
                let result =
                    if self.core.connection_id == Some(connection_id) && !self.core.duplicate(id) {
                        self.core.control(id, command, Instant::now()).map(|_| ())
                    } else {
                        Err(anyhow::anyhow!("remote connection changed"))
                    };
                if let Err(error) = result
                    && let Some(observer) = &self.observer
                {
                    observer(EmbeddedEvent::Reply {
                        id,
                        result: Err(error.to_string()),
                    });
                }
            }
            Incoming::Select {
                id,
                connection_id,
                intent,
            } => {
                if let Err(error) = self.select_mapping(id, connection_id, intent)
                    && let Some(observer) = self.observer.clone()
                {
                    observer(EmbeddedEvent::Reply {
                        id,
                        result: Err(error.to_string()),
                    });
                }
            }
            Incoming::Command(request) => {
                let id = request.id;
                if let Err(error) = self.command(request) {
                    self.error(id, "command", format!("{error:#}"))?;
                }
            }
            Incoming::CommandError(error) => self.error(0, "invalid_json", error)?,
            Incoming::Connected { id, peer } => {
                self.core.on_connected();
                self.emit(json!({"event":"connected","id":id,"peer":peer}))?;
            }
            Incoming::Disconnected { id, reason } => {
                self.views.resume = Default::default();
                self.ime = crate::ime::Ime::default();
                self.core.on_disconnected(&reason)?;
                self.emit(json!({"event":"disconnected","id":id,"reason":reason}))?;
                if let Some(observer) = self.observer.clone() {
                    self.apply_effects()?;
                    observer(EmbeddedEvent::Disconnected(reason));
                    return Ok(());
                }
            }
            Incoming::Server(event) => {
                let embedded = self.observer.is_some();
                if embedded || self.viewport.pending.is_some() {
                    event.validate()?;
                }
                if embedded {
                    self.observe_interruption(&event);
                    self.observe_foreground(&event);
                    self.observe_window_pictures(&event);
                }
                use anyremote_session::ServerEvent::*;
                self.audio.server(&event);
                self.microphone.server(&event);
                if embedded || self.viewport.pending.is_some() {
                    self.viewport_reply(&event)?;
                }
                if embedded {
                    self.restore_reply(&event);
                    self.window_mode_reply(&event)?;
                    self.hit_reply(&event)?;
                    if let Some(drag) = &mut self.source_drag {
                        drag.observe(&event);
                        let ack = drag.acknowledged(&event);
                        if ack == Some(false) {
                            self.source_drag = None;
                        }
                        self.follow_source_drag();
                        if ack == Some(true) {
                            self.flush_drag_motion(false)?;
                        }
                    }
                    if self.ime.rejected_write(&event) {
                        self.ime_unavailable = true;
                        self.refresh_mapping_title()?;
                    }
                    self.ime.server(&event);
                }
                if let Fault {
                    attachment: Some(id),
                    error,
                } = &*event
                    && self.core.attachment.as_ref().is_some_and(|a| a.id == *id)
                    && matches!(
                        error.code,
                        anyremote_session::ErrorCode::Codec
                            | anyremote_session::ErrorCode::Platform
                    )
                {
                    self.picture_error()?;
                    self.error(0, "remote_media", &error.message)?;
                }
                self.directory_dirty |= matches!(
                    &*event,
                    Apps { .. }
                        | Launchers { .. }
                        | WindowsSessionStatus { .. }
                        | WindowsSessionChanged { .. }
                        | LocalReturnRequested { .. }
                        | AppLaunched { .. }
                        | AppCloseRequested { .. }
                        | AppChanged { .. }
                        | AppExited { .. }
                );
                self.core.server(*event, Instant::now())?;
            }
            Incoming::MediaError(error) => {
                // An unidentifiable stream error cannot be attributed to the selected window.
                self.error(0, "media", error)?;
            }
            Incoming::EndOfInput => self.running = false,
        }
        self.apply_effects()
    }
    fn native(&mut self, event: viewer::Event) -> Result<()> {
        match event {
            viewer::Event::ImeUnavailable => {
                if !self.core.is_desktop() {
                    self.ime_unavailable = true;
                    self.refresh_mapping_title()?;
                }
            }
            viewer::Event::Ime(editor, edit) => {
                if self.input_geometry_ready()
                    && (!self.core.is_desktop()
                        || self.core.desktop_text
                            && self
                                .view
                                .video
                                .header()
                                .and_then(|h| {
                                    self.view.viewer.ime_placement(
                                        h,
                                        self.ime.placement_in_image(h, &self.core.windows)?,
                                    )
                                })
                                .is_some())
                {
                    self.ime.enqueue(editor, edit);
                }
            }
            viewer::Event::Command(line) => match commands::parse(line.trim()) {
                Ok(request) => {
                    let id = request.id;
                    if let Err(error) = self.command(request) {
                        self.error(id, "command", format!("{error:#}"))?;
                    }
                }
                Err(error) => self.error(0, "invalid_json", error)?,
            },
            viewer::Event::Action(action) => {
                use viewer::Action;
                let command = match action {
                    Action::List => Some(Command::List),
                    Action::SelectView(target) => Some(selection_command(target)),
                    Action::Attach => Some(selection_command(
                        self.view
                            .viewer
                            .selected_view()
                            .context("select an APP or desktop first")?,
                    )),
                    Action::Detach => Some(Command::Detach),
                    Action::State => Some(Command::State),
                    Action::Keyframe => Some(Command::Keyframe),
                    Action::Connect => Some(Command::Reconnect),
                    Action::Disconnect => Some(Command::Disconnect),
                    Action::Focus => {
                        self.view.viewer.focus_surface()?;
                        None
                    }
                    Action::ClearLog => None,
                };
                if let Some(command) = command {
                    self.command(Request { id: 0, command })?;
                }
            }
            viewer::Event::Key(raw) => self.physical_input(PhysicalInput::Key(raw))?,
            viewer::Event::Focus(focused) => {
                self.core.input.focus(focused);
                if focused {
                    // SAFETY: read-only physical state; blocking held keys does not synthesize input.
                    self.core.input.reconcile_released(
                        |key| unsafe { GetAsyncKeyState(i32::from(key.virtual_key)) } < 0,
                    );
                    // SAFETY: snapshot only blocks held keys until their native release.
                    let held = (8u16..=254)
                        .filter(|key| !matches!(*key, 0x10..=0x12 | 0xe5 | 0xe7))
                        .filter(|key| unsafe { GetAsyncKeyState(i32::from(*key)) } < 0)
                        .collect::<Vec<_>>();
                    self.core.input.block_held(held);
                    if self.core.remote_allowed()
                        && self.core.attachment.is_some()
                        && !self.core.switching.busy()
                    {
                        self.activate(0)?;
                    }
                } else {
                    self.cancel_pointer_gesture();
                    self.core.release(Instant::now())?;
                }
                self.emit(
                    json!({"event":"focus","focused":focused,"epoch":self.core.input.epoch()}),
                )?;
            }
            viewer::Event::FrameGesture(press, outcome) => {
                self.native_frame_result(press, outcome)?
            }
            viewer::Event::WindowMode {
                attachment,
                previous,
                current,
            } => {
                if self.core.window_mode_control
                    && self
                        .viewport_target()
                        .is_some_and(|t| t.attachment == attachment)
                {
                    self.view.modes.local(previous, current);
                    self.cancel_pointer_gesture();
                    self.view.picture.prepare();
                    self.view.layout = None;
                    self.core.release(Instant::now())?;
                }
            }
            viewer::Event::Viewport {
                attachment,
                current,
            } => {
                if self.restoration.is_none()
                    && !self.view.modes.blocks_input()
                    && self
                        .viewport_target()
                        .is_some_and(|t| t.attachment == attachment)
                {
                    self.set_viewport(0, current)
                        .inspect_err(|error| self.view.picture.fail(&error.to_string()))?;
                }
            }
            viewer::Event::Overflow => {
                self.cancel_pointer_gesture();
                self.core.release(Instant::now())?;
                self.error(
                    0,
                    "native_queue",
                    "native event queue overflow; input released",
                )?;
            }
            viewer::Event::CaptureLost => {
                self.cancel_pointer_gesture();
                if self.core.attachment.is_some()
                    && self.core.input.focused()
                    && !self.core.switching.busy()
                {
                    self.core.release(Instant::now())?;
                }
            }
            viewer::Event::Close => self.running = false,
            event => self.native_pointer(event)?,
        }
        self.apply_effects()
    }
    fn native_pointer(&mut self, event: viewer::Event) -> Result<()> {
        if !self.input_geometry_ready()
            || !self.core.remote_allowed()
            || !self.core.input.focused()
            || self.core.switching.busy()
        {
            if let viewer::Event::Button(_, button, false) = event
                && self.core.input.owns_button(button)
            {
                self.cancel_pointer_gesture();
                self.core.release(Instant::now())?;
            }
            return Ok(());
        }
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        let local = match event {
            viewer::Event::Move(p) | viewer::Event::Button(p, ..) | viewer::Event::Wheel(p, ..) => {
                p
            }
            _ => unreachable!(),
        };
        let visible = local
            .in_frame(header)
            .filter(|p| in_view(*p, header.size, &header.mapping));
        let signed = local.signed_in_frame(header);
        let mut final_move = None;
        let pointer = match event {
            viewer::Event::Move(_) => {
                let point = if self.drag.held() {
                    signed.and_then(|p| self.drag.motion(header, p))
                } else {
                    visible
                };
                if local.press != 0
                    && let Some(screen) = local.screen
                {
                    return self.physical_input(PhysicalInput::Motion {
                        point,
                        screen,
                        press: local.press,
                    });
                }
                let Some(point) = point else { return Ok(()) };
                Pointer::Move(point)
            }
            viewer::Event::Button(_, button, true) => {
                let Some(point) = visible.filter(|p| self.drag.down(header, *p, button)) else {
                    return Ok(());
                };
                Pointer::Button {
                    point,
                    button,
                    down: true,
                }
            }
            viewer::Event::Button(_, button, false) => {
                if self.drag.owns(button) {
                    final_move = signed.and_then(|p| self.drag.motion(header, p));
                }
                let Some(point) = self.drag.up(button).or(visible) else {
                    if self.core.input.owns_button(button) {
                        self.core.release(Instant::now())?;
                    }
                    return Ok(());
                };
                Pointer::Button {
                    point,
                    button,
                    down: false,
                }
            }
            viewer::Event::Wheel(_, delta, horizontal) => {
                let Some(point) = visible else { return Ok(()) };
                Pointer::Wheel {
                    point,
                    delta,
                    horizontal,
                }
            }
            _ => unreachable!(),
        };
        if matches!(
            pointer,
            Pointer::Button {
                button: Button::Left,
                down: false,
                ..
            }
        ) && local.press != 0
            && let Some(screen) = local.screen
        {
            self.physical_input(PhysicalInput::Motion {
                point: final_move,
                screen,
                press: local.press,
            })?;
        } else if let Some(p) = final_move {
            self.physical_input(PhysicalInput::Pointer(Pointer::Move(p), local.press))?;
        }
        self.physical_input(PhysicalInput::Pointer(pointer, local.press))
    }

    fn follow_source_drag(&mut self) {
        if let Some(drag) = &mut self.source_drag
            && (!self.core.remote_allowed()
                || self.core.switching.busy()
                || !self.core.input.focused()
                || !self.core.input.synchronized()
                || self.core.input.epoch() != drag.epoch
                || self.core.input.arming()
                || !self.core.foreground()
                || self
                    .view
                    .video
                    .header()
                    .is_none_or(|h| !self.view.viewer.follow_drag(drag, h)))
        {
            self.source_drag = None;
        }
    }

    fn flush_drag_motion(&mut self, terminal: bool) -> Result<()> {
        let Some(drag) = &mut self.source_drag else {
            return Ok(());
        };
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        if let Some((hit, point)) = drag.next(terminal) {
            let command = InputCommand::PointerMove {
                epoch: drag.epoch,
                mapping_id: header.mapping_id,
                point,
            };
            let id = self
                .core
                .send_bound_input(vec![0], command, Some(hit), Instant::now())?;
            drag.sent(id);
        }
        Ok(())
    }

    fn physical_input(&mut self, input: PhysicalInput) -> Result<()> {
        if let Some(test) = self.hit_test.as_mut() {
            if !test.push(input) {
                self.cancel_pointer_gesture();
                self.core.release(Instant::now())?;
            }
            return Ok(());
        }
        let (pointer, press) = match input {
            PhysicalInput::Key(raw) => {
                self.source_drag = None;
                return self.key(
                    0,
                    raw,
                    self.core.input.focused()
                        && !self.core.input.arming()
                        && self.core.foreground(),
                );
            }
            PhysicalInput::Motion {
                screen,
                point,
                press,
            } => {
                if self.core.input.owns_button(Button::Left)
                    && let Some(drag) = self.source_drag.as_mut()
                    && let Some((_, original)) = drag.original_point(press, Some(screen))
                {
                    drag.queue(original);
                    return self.flush_drag_motion(false);
                }
                let Some(point) = point else { return Ok(()) };
                (Pointer::Move(point), press)
            }
            PhysicalInput::Pointer(pointer, press) => (pointer, press),
        };
        let Some(header) = self.view.video.header().cloned() else {
            return Ok(());
        };
        let release = matches!(
            pointer,
            Pointer::Button {
                button: Button::Left,
                down: false,
                ..
            }
        );
        if release && self.source_drag.is_some() {
            self.flush_drag_motion(true)?;
        } else if !matches!(pointer, Pointer::Move(_)) {
            self.source_drag = None;
        }
        if self.observer.is_some()
            && press != 0
            && let Pointer::Button {
                point,
                button: Button::Left,
                down: true,
            } = pointer
            && let Some((root, _, surfaces)) = header.mapping.window()
            && hit_surface(point, header.size, surfaces)
                .is_some_and(|s| s.window_id == root && s.enabled)
        {
            let now = Instant::now();
            let request = self.core.control(
                0,
                Control::WindowHitTest {
                    attachment: header.attachment,
                    mapping_id: header.mapping_id,
                    window_id: root,
                    point,
                },
                now,
            )?;
            self.hit_drag = anyremote_session::RequestId::new(request).and_then(|hit| {
                self.view
                    .viewer
                    .observe_drag(hit, press, self.core.input.epoch(), point, &header)
            });
            self.hit_test = Some(HitTest::new(request, root, point, press, &header, now));
            return Ok(());
        }
        self.forward_pointer(&header, pointer)?;
        // Release the real button immediately. Only its measured final geometry
        // may still be in transit after native capture ends.
        if release && let Some(drag) = &mut self.source_drag {
            if drag.release(press, Instant::now()) {
                // The matching frame may already be on screen while physical
                // button-up is waiting in the native message queue.
                self.follow_source_drag();
            } else {
                self.source_drag = None;
            }
        }
        Ok(())
    }

    fn cancel_pointer_gesture(&mut self) {
        self.source_drag = None;
        self.hit_drag = None;
        self.view.selection_press = None;
        self.hit_test = None;
        self.drag = Default::default();
        self.view.viewer.cancel_frame_gesture();
    }

    fn hit_frame(&self, test: &HitTest) -> Option<VideoHeader> {
        let header = self.view.video.header()?;
        if !self.input_geometry_ready()
            || !self.core.remote_allowed()
            || !self.core.input.focused()
            || !self.view.viewer.has_input_focus()
            || self.core.switching.busy()
            || !test.current(header, Instant::now())
            || !self
                .core
                .attachment
                .as_ref()
                .is_some_and(|a| a.id == header.attachment)
        {
            return None;
        }
        let (_, geometry, _) = header.mapping.window()?;
        self.core
            .windows
            .iter()
            .any(|w| {
                w.window_id == test.window
                    && w.visible
                    && w.enabled
                    && !w.minimized
                    && w.geometry.layout_revision == geometry.layout_revision
                    && w.geometry.window == geometry.window
                    && w.geometry.client == geometry.client
            })
            .then(|| header.clone())
    }

    fn hit_reply(&mut self, event: &ServerEvent) -> Result<()> {
        if !self.hit_test.as_ref().is_some_and(|test| {
            !test.waiting_native
                && event
                    .request_id()
                    .is_some_and(|id| id.get() == test.request)
        }) {
            return Ok(());
        }
        let mut test = self.hit_test.take().expect("matched pending hit test");
        let tracking = self.hit_drag.take();
        let Some((header, hit)) = self.hit_frame(&test).zip(test.result(event)) else {
            self.cancel_pointer_gesture();
            if let ServerEvent::Error { error, .. } = event {
                self.error(0, "window_hit", &error.message)?;
            }
            self.core.release(Instant::now())?;
            return Ok(());
        };
        if !test.chord
            && let ServerEvent::WindowHitTest {
                supports_root_drag: true,
                hit: anyremote_session::WindowHit::Client,
                mapping_id,
                ..
            } = event
            && self.core.input.synchronized()
            && !self.core.input.arming()
            && self.core.foreground()
            && self.input_geometry_ready()
            && let Some(request) = anyremote_session::RequestId::new(test.request)
            && let Some(tracking) = tracking.filter(|drag| drag.epoch == self.core.input.epoch())
        {
            let pointer = Pointer::Button {
                point: test.point,
                button: Button::Left,
                down: true,
            };
            if let Some(command) = self.core.input.pointer(*mapping_id, pointer) {
                self.core
                    .send_bound_input(vec![0], command, Some(request), Instant::now())?;
                self.source_drag = Some(tracking);
                for input in test.following {
                    self.physical_input(input)?;
                }
                return Ok(());
            }
        }
        if test.chord || !self.view.viewer.handles_hit(hit) {
            return self.finish_hit(test, &header, true);
        }
        if test.released {
            return self.finish_hit(test, &header, false);
        }
        // A queued mouse/key message can turn this solo press into a chord
        // before User32 takes capture. Hold its input until WndProc rechecks.
        self.view
            .viewer
            .frame_gesture(test.press, header.attachment, hit, test.deadline)?;
        test.waiting_native = true;
        self.hit_test = Some(test);
        Ok(())
    }

    fn finish_hit(&mut self, mut test: HitTest, header: &VideoHeader, remote: bool) -> Result<()> {
        if remote {
            self.forward_pointer(
                header,
                Pointer::Button {
                    point: test.point,
                    button: Button::Left,
                    down: true,
                },
            )?;
        } else {
            test.consume_local_press();
            self.core.release(Instant::now())?;
        }
        for input in test.following {
            self.physical_input(input)?;
        }
        Ok(())
    }

    fn native_frame_result(
        &mut self,
        press: u64,
        outcome: crate::hit_test::GestureOutcome,
    ) -> Result<()> {
        if !self
            .hit_test
            .as_ref()
            .is_some_and(|t| t.waiting_native && t.press == press)
        {
            return Ok(());
        }
        let test = self
            .hit_test
            .take()
            .expect("native gesture matches the pending press");
        if let Some(remote) = outcome.remote(test.chord)
            && let Some(header) = self.hit_frame(&test)
        {
            self.finish_hit(test, &header, remote)
        } else {
            self.cancel_pointer_gesture();
            self.core.release(Instant::now())
        }
    }

    fn forward_pointer(&mut self, header: &VideoHeader, pointer: Pointer) -> Result<()> {
        let release = matches!(pointer, Pointer::Button { down: false, .. });
        if !release
            && !self.core.input.arming()
            && self.core.input.synchronized()
            && !self.core.foreground()
        {
            if matches!(pointer, Pointer::Button { down: true, .. }) {
                self.activate(0)?;
            } else {
                return Ok(());
            }
        }
        if !self.core.input.synchronized() || self.core.input.arming() {
            if matches!(pointer, Pointer::Button { down: true, .. }) && !self.core.input.arming() {
                self.activate(0)?;
            }
            if self.core.input.arming()
                && let Err(error) = self.core.input.queue_pointer(header, pointer)
            {
                self.core.release(Instant::now())?;
                return Err(error);
            }
            return Ok(());
        }
        self.pointer(0, pointer)
    }
    fn flush_pointer(&mut self) -> Result<()> {
        if self
            .source_drag
            .as_ref()
            .and_then(|drag| drag.release_deadline())
            .is_some_and(|end| Instant::now() >= end)
        {
            self.source_drag = None;
        }
        if self.hit_test.as_ref().is_some_and(|test| {
            !self.core.remote_allowed()
                || !self.core.input.focused()
                || self.core.switching.busy()
                || self
                    .view
                    .video
                    .header()
                    .is_none_or(|h| !test.current(h, Instant::now()))
        }) {
            self.cancel_pointer_gesture();
            self.core.release(Instant::now())?;
        }
        if !self.core.remote_allowed() || !self.input_geometry_ready() {
            return self.apply_effects();
        }
        self.core
            .resume_input(self.view.video.header(), Instant::now())?;
        if self.observer.is_some()
            && let Some(picture) = self.current_desktop_picture()
            && self.desktop_picture != Some(picture)
        {
            self.desktop_picture = Some(picture);
            self.refresh_mapping_title()?;
            if self.view.viewer.has_input_focus()
                && self.core.input.focused()
                && !self.core.input.arming()
                && !self.core.switching.busy()
            {
                self.activate(0)?;
            }
        }
        let effects = self.core.input.poll(
            self.view.video.header(),
            self.core.foreground(),
            &self.core.windows,
            Instant::now(),
        )?;
        for effect in effects {
            match effect {
                PointerEffect::Send(command) => {
                    self.core.send_input(vec![0], command, Instant::now())?
                }
                PointerEffect::BeginClick { point, button } => {
                    self.begin_click(0, point, button)?
                }
                PointerEffect::Release(reason) => {
                    self.core.release(Instant::now())?;
                    self.error(0, reason, "input handshake cancelled; held input released")?;
                }
            }
        }
        self.apply_effects()
    }
    fn refresh_status(&mut self) {
        if self.observer.is_some() {
            return;
        }
        let input = if !self.core.connected() {
            "Disconnected - Connect to retry"
        } else if !self.core.remote_allowed() {
            "Remote control unavailable - local Windows session authorization required"
        } else if self.core.switching.busy() {
            "Switching view - waiting for attachment cleanup / acknowledgment"
        } else if self.core.attachment.is_none() {
            "Select a remote APP or desktop and Attach"
        } else if self.core.input.arming() {
            "Input waiting for reset acknowledgment and a fresh picture"
        } else if !self.core.input.focused() {
            "Input paused - click the video to control the remote view"
        } else if !self.core.input.synchronized() {
            "Input paused - click the video to enable input"
        } else if !self.core.foreground() {
            "Input paused - remote window is not foreground; click to activate"
        } else {
            "Input ready - remote view accepts mouse and keyboard"
        };
        let status = format!(
            "{input} | view {:?} | switching to {:?} | attachment {} | epoch {} | frame {} | pending {}",
            self.core.attachment.as_ref().map(|a| a.target),
            self.core.switching.desired().and_then(|s| s.target),
            self.core.attachment.as_ref().map_or(0, |a| a.id),
            self.core.input.epoch(),
            self.view.video.rendered(),
            self.core.pending_count()
        );
        if status != self.last_status {
            self.view.viewer.set_status(&status);
            self.last_status = status;
        }
    }
}

fn selection_command(target: SelectionTarget) -> Command {
    match target {
        SelectionTarget::Window(window_id) => Command::Attach { window_id },
        SelectionTarget::Desktop(display_id) => Command::Desktop { display_id },
    }
}

fn stdin(events: Events) -> Result<()> {
    std::thread::Builder::new()
        .name("debug-client-stdin".into())
        .spawn(move || {
            let input = std::io::stdin();
            let mut reader = input.lock();
            loop {
                let mut line = String::new();
                match reader.by_ref().take(64 * 1024 + 2).read_line(&mut line) {
                    Ok(0) => {
                        let _ = events.blocking_send(Incoming::EndOfInput);
                        break;
                    }
                    Ok(_) => {
                        let oversized = line.len() > 64 * 1024;
                        let event = match commands::parse(line.trim()) {
                            Ok(request) => Incoming::Command(request),
                            Err(error) => Incoming::CommandError(error.to_string()),
                        };
                        if events.blocking_send(event).is_err() {
                            break;
                        }
                        if oversized {
                            let _ = events.blocking_send(Incoming::EndOfInput);
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = events.blocking_send(Incoming::CommandError(error.to_string()));
                        let _ = events.blocking_send(Incoming::EndOfInput);
                        break;
                    }
                }
            }
        })?;
    Ok(())
}

pub fn run() -> Result<()> {
    let Some(arguments) = arguments()? else {
        return Ok(());
    };
    run_viewer(arguments, None, None)
}

pub(crate) fn embedded(
    address: SocketAddr,
    identity: PathBuf,
    software: bool,
    startup: Startup,
    observer: Rc<dyn Fn(EmbeddedEvent)>,
) -> Result<()> {
    run_viewer(
        Arguments {
            address,
            identity,
            software,
            no_activate: false,
            stdio: false,
            audio: true,
            attach: None,
        },
        Some(startup),
        Some(observer),
    )
}

fn run_viewer(
    arguments: Arguments,
    startup: Option<Startup>,
    observer: Option<Rc<dyn Fn(EmbeddedEvent)>>,
) -> Result<()> {
    // TSF and Shell belong to the interactive mapped window's STA. Debug
    // capture keeps its established MTA. The decoder has its own MTA in both.
    let apartment = if observer.is_some() {
        COINIT_APARTMENTTHREADED
    } else {
        COINIT_MULTITHREADED
    };
    // SAFETY: this GUI thread balances initialization after window teardown.
    unsafe {
        CoInitializeEx(None, apartment).ok()?;
    }
    let _apartment = Apartment;
    let viewer = Viewer::new(arguments.no_activate, observer.is_some())?;
    let device = Device::new(if arguments.software {
        DevicePolicy::Warp
    } else {
        DevicePolicy::HardwareOrWarp
    })?;
    let decoder_options = DecoderOptions {
        backend: if device.kind() == DeviceKind::Warp {
            DecoderBackend::Software
        } else {
            DecoderBackend::D3d11
        },
        ..DecoderOptions::default()
    };
    let initial_backend = match decoder_options.backend {
        DecoderBackend::Software => "software",
        DecoderBackend::D3d11 => "d3d11",
    };
    // SAFETY: query the owning GUI thread after CreateWindow established its message queue.
    let thread_id = unsafe { GetCurrentThreadId() };
    let (event_sender, event_receiver) = mpsc::channel(128);
    let window = viewer.hwnd().0 as isize;
    let events = Events {
        sender: event_sender,
        wake: Arc::new(move || viewer::wake_window(window, thread_id)),
    };
    let frames = Arc::new(Mutex::new(FrameQueue::new()));
    let views = Views::new(device.clone(), decoder_options.clone(), events.wake.clone());
    let video = VideoView::new(device, decoder_options, frames.clone(), events.wake.clone())?;
    let audio = crate::playback::Output::new(events.wake.clone());
    let (network, worker) = network::start(
        arguments.address,
        arguments.identity,
        events.clone(),
        views.routes.clone(),
        audio.receiver(),
    )?;
    if arguments.stdio {
        stdin(events.clone())?;
    }
    let mut client = Client {
        core: ClientCore::new(arguments.attach),
        exchange: None,
        ime: crate::ime::Ime::default(),
        view: ViewSlot {
            video,
            viewer,
            frames,
            attachment: None,
            layout: None,
            parked_presentation: viewport_state::Presentation::Unrestricted,
            picture: Default::default(),
            selection_press: None,
            configured: false,
            background_once: false,
            modes: Default::default(),
        },
        views,
        audio,
        microphone: Default::default(),
        wake: events.wake.clone(),
        audio_enabled: arguments.audio,
        network,
        thread_id,
        last_status: String::new(),
        running: true,
        defer_window_focus: startup.as_ref().is_some_and(|s| s.defer_window_focus),
        observer,
        shown: None,
        desktop_picture: None,
        reported_attachment: None,
        hit_test: None,
        hit_drag: None,
        source_drag: None,
        viewport: ViewportState::default(),
        restoration: None,
        drag: Default::default(),
        recovering_picture: false,
        ime_unavailable: false,
        directory_dirty: true,
        last_directory: None,
    };
    client.emit(
        json!({"event":"ready","viewer_hwnd":format!("0x{:X}",client.view.viewer.hwnd().0 as usize),"surface_hwnd":format!("0x{:X}",client.view.viewer.surface_hwnd().0 as usize),"backend":initial_backend}),
    )?;
    client.core.connect(0)?;
    client.apply_effects()?;
    let stop = if let Some(startup) = startup {
        startup
            .ready
            .send(events.clone())
            .map_err(|_| anyhow::anyhow!("launcher cancelled startup"))?;
        Some(startup.stop)
    } else {
        None
    };
    let pump = Rc::new(RefCell::new(ViewerPump {
        client,
        events: event_receiver,
        stop,
        failure: None,
    }));
    let modal = pump.clone();
    let handler = viewer::ModalService::install(move || modal.try_borrow_mut().ok()?.service());
    let result = (|| -> Result<()> {
        loop {
            let mut message = MSG::default();
            // SAFETY: dispatch only this thread's messages. Release the state
            // borrow before DispatchMessage can enter the system move/size loop.
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    if message.message == WM_QUIT {
                        pump.borrow_mut().client.running = false;
                        break;
                    }
                    let ime_surface = {
                        let p = pump.borrow();
                        if p.client.view.viewer.local_message(&message) {
                            continue;
                        }
                        p.client.observer.is_some()
                            && (message.hwnd == p.client.view.viewer.surface_hwnd()
                                || p.client.views.is_surface(message.hwnd))
                    };
                    if ime_surface {
                        crate::native_ime::dispatch(&message);
                    } else {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
            let Some(timeout) = pump.borrow_mut().service() else {
                break;
            };
            if timeout == 0 {
                continue;
            }
            ensure!(
                // SAFETY: no handle array; posted messages wake the GUI thread.
                unsafe {
                    MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                } != WAIT_FAILED,
                "viewer message wait failed"
            );
        }
        Ok(())
    })();
    drop(handler);
    let mut state = pump.borrow_mut();
    let _ = state.client.network.try_send(Outgoing::Quit);
    let failure = state.failure.take();
    drop(state);
    drop(pump);
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("network worker panicked"))?;
    result.and_then(|()| failure.map_or(Ok(()), Err))
}

struct ViewerPump {
    client: Client,
    events: mpsc::Receiver<Incoming>,
    stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    failure: Option<anyhow::Error>,
}

impl ViewerPump {
    fn service(&mut self) -> Option<u32> {
        if !self.client.running
            || self.failure.is_some()
            || self
                .stop
                .as_ref()
                .is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire))
        {
            return None;
        }
        match self.poll() {
            Ok(wait) if self.client.running => Some(wait),
            Ok(_) => None,
            Err(error) => {
                self.failure = Some(error);
                None
            }
        }
    }

    fn poll(&mut self) -> Result<u32> {
        let client = &mut self.client;
        for (owner, event) in viewer::drain_routed() {
            if let Err(error) = client.native_for_view(owner, event) {
                client.error(0, "native_input", format!("{error:#}"))?;
            }
            // A failed adapter operation can still queue required cleanup.
            client.apply_effects()?;
        }
        for _ in 0..128 {
            match self.events.try_recv() {
                Ok(event) => client.incoming(event)?,
                Err(_) => break,
            }
        }
        client.flush_view_requests()?;
        client.sync_window_modes()?;
        client.apply_effects()?;
        let attachment = (client.core.remote_allowed() && !client.core.switching.busy())
            .then_some(client.core.attachment.as_ref())
            .flatten();
        let presentation = if client.observer.is_some() {
            client
                .viewport
                .presentation_for(attachment.map(|a| a.target), client.restoration.is_some())
        } else {
            viewport_state::Presentation::Unrestricted
        };
        let update = client
            .view
            .video
            .tick(attachment, &client.view.viewer, presentation)
            .inspect_err(|error| client.view.picture.fail(&error.to_string()))?;
        client.apply_video(update)?;
        let parked_ready = client.tick_parked()?;
        client.flush_selection_press()?;
        client.flush_pointer()?;
        client.sync_ime()?;
        client.refresh_status();
        if !client.running {
            return Ok(u32::MAX);
        }
        if client.observer.is_some() {
            // Creating a replacement HWND can enqueue its initial viewport
            // after this pump drained native input. The host cannot accept
            // another Attach while negotiating that viewport.
            let viewport_pending =
                viewer::has_pending_events() || client.viewport.pending.is_some();
            client
                .views
                .resume
                .advance(&mut client.core, viewport_pending)?;
        }
        client.core.timeout(Instant::now())?;
        client.apply_effects()?;
        let deadline = [
            client.core.deadline(),
            client.microphone.deadline(),
            client.view.video.deadline(),
            client.core.input.deadline(),
            client.hit_test.as_ref().map(|test| test.deadline),
            client
                .source_drag
                .as_ref()
                .and_then(|drag| drag.release_deadline()),
        ]
        .into_iter()
        .flatten()
        .min();
        if (client.view.video.can_submit()
            && client.core.remote_allowed()
            && client.core.attachment.is_some()
            && !client.core.switching.busy()
            && client
                .view
                .frames
                .lock()
                .expect("frame queue poisoned")
                .len()
                > 0)
            || parked_ready
            || viewer::has_pending_events()
            || !self.events.is_empty()
        {
            return Ok(0);
        }
        let timeout = deadline.map_or(u32::MAX, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX - 1)) as u32
        });
        Ok(timeout)
    }
}
