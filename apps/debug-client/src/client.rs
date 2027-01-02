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
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState},
        WindowsAndMessaging::*,
    },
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
    telemetry: Arc<network::NetTelemetry>,
    last_user_activity: Option<Instant>,
    last_freeze_dump: Option<Instant>,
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
    pointer_route: PointerRoute,
    caption_snap: Option<pointer::CaptionSnap>,
    caption_menu: Option<pointer::CaptionMenuProbe>,
    pending_touch_replay: std::collections::VecDeque<(u64, viewer::PointerSample, Instant)>,
    released_input: Option<crate::hit_test::ReleaseOrder>,
    recent_client_hit: Option<crate::hit_test::RecentClientHit>,
    mapped_input: pointer::MappedInput,
    viewport: ViewportState,
    restoration: Option<viewport_state::Restoration>,
    drag: crate::drag::Drag,
    recovering_picture: bool,
    ime_unavailable: bool,
    pending_hover: Option<(u64, u64, [i32; 2])>,
    hover_lane: pointer::StreamInputLane,
    last_sent_hover: Option<(u64, u64, [i32; 2], u8)>,
    pending_hover_wheel: Option<pointer::PendingHoverWheel>,
    hover_wheel_lane: pointer::StreamInputLane,
    pending_focused_move: Option<[i32; 2]>,
    focused_move_lane: pointer::StreamInputLane,
    last_sent_focused_move: Option<(u64, [i32; 2], u8)>,
    pending_focused_wheel: Option<pointer::PendingWheel>,
    focused_wheel_lane: pointer::StreamInputLane,
    transient_popup_focused: bool,
    last_media_error_log: Option<Instant>,
    suppressed_media_errors: u64,
    diag_cursor: u64,
    diag_wire: Option<u64>,
    diag_flush_at: Option<Instant>,
    last_key_was_native: bool,
    stale_owned_since: Option<Instant>,
    pending_topology_notify_at: Option<Instant>,
    suppress_position_report_until: Option<Instant>,
}

#[path = "client_pointer.rs"]
mod pointer;
use pointer::PointerRoute;

#[derive(Clone, Eq, PartialEq)]
struct DirectoryState {
    audio_session_supported: bool,
    microphone_attachment: Option<u64>,
    microphone_enabled: bool,
    microphone_session_supported: bool,
    microphone_demanded: bool,
    microphone_capturing: bool,
    microphone_error: Option<String>,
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
            .filter(|_| self.core.remote_allowed() && !self.core.is_desktop())
            .map(|attachment| (attachment, self.core.input.epoch()));
        let frame = self.view.video.header();
        let policy = match self.pointer_route.text_input_policy() {
            pointer::PointerTextPolicy::Ready if self.core.input.has_pressed_buttons() => {
                pointer::PointerTextPolicy::KeepOpen
            }
            policy => policy,
        };
        let candidate = if policy == pointer::PointerTextPolicy::Close
            || self.view.viewer.is_transient_popup()
        {
            None
        } else {
            authority.and_then(|(attachment, keyboard_epoch)| {
                let frame = frame?;
                if !self.core.input.focused()
                    || !self.core.input.synchronized()
                    || self.core.input.arming()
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
                                        let same_active_lease = self.ime.active_target()
                                            == Some(crate::ime::Target {
                                                attachment,
                                                keyboard_epoch,
                                                window: w.window_id,
                                                desktop_revision: None,
                                            });
                                        window_ime_surface_matches(w, surface, same_active_lease)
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
            })
        };
        let target = match policy {
            pointer::PointerTextPolicy::Ready => candidate,
            pointer::PointerTextPolicy::KeepOpen => candidate.filter(|c| {
                self.ime
                    .active_target()
                    .is_some_and(|active| active.same_identity(*c))
            }),
            pointer::PointerTextPolicy::Close => None,
        };
        let placement = frame.and_then(|header| {
            self.view.viewer.ime_placement(
                header,
                self.ime.placement_in_image(header, &self.core.windows)?,
            )
        });
        let previous_active = self.ime.active_target();
        if let Some(command) = self.ime.next_at(
            target,
            authority,
            frame.map(|h| h.mapping_id),
            Instant::now(),
        ) {
            if matches!(command, anyremote_session::TextCommand::Close { .. }) {
                crate::log_diagnostic(&format!(
                    "ime closing lease: active={previous_active:?} desired={target:?} policy={policy:?} foc={} sync={} arm={} geo={}",
                    self.core.input.focused(),
                    self.core.input.synchronized(),
                    self.core.input.arming(),
                    self.input_geometry_ready(),
                ));
            }
            match self.core.text_request(0, command.clone(), Instant::now()) {
                Ok(wire) => self.ime.sent(wire, &command),
                Err(error) => {
                    self.ime.send_failed();
                    self.error(0, "remote_text", error)?;
                }
            }
        }
        let editor = self.ime.local_editor(target, placement);
        let keep_ime_attached = target.is_some() && self.ime.is_opening_or_retrying();
        crate::native_ime::sync_with_policy(
            self.view.viewer.surface_hwnd(),
            editor,
            self.ime.context(),
            placement,
            keep_ime_attached,
            self.ime.context_seq(),
        );
        if self.ime_unavailable && editor.is_some() {
            self.ime_unavailable = false;
            self.refresh_mapping_title()?;
        }
        Ok(())
    }
    fn emit(&self, value: Value) -> Result<()> {
        if self.observer.is_none() {
            emit(value)?;
        } else if value["event"] == "error" {
            crate::log_diagnostic(&format!(
                "Mapped viewer {}: {}",
                value["code"], value["message"]
            ));
        }
        Ok(())
    }

    fn flush_client_diagnostics(&mut self) -> Result<()> {
        if !self.core.client_telemetry_supported
            || !self.core.connected()
            || self.diag_wire.is_some()
        {
            return Ok(());
        }
        let (count, urgent) = crate::peek_diagnostics_since(self.diag_cursor);
        if count == 0 {
            self.diag_flush_at = None;
            return Ok(());
        }
        const COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(1500);
        let now = Instant::now();
        if !urgent && count < 8 {
            let due = *self.diag_flush_at.get_or_insert(now + COALESCE_WINDOW);
            if now < due {
                return Ok(());
            }
        }
        self.diag_flush_at = None;
        let lines = crate::drain_diagnostics_since(&mut self.diag_cursor, 32);
        if lines.is_empty() {
            return Ok(());
        }
        match self
            .core
            .control(0, Control::ReportClientDiagnostics { lines }, now)
        {
            Ok(wire) => self.diag_wire = Some(wire),
            Err(_) => self.diag_wire = None,
        }
        Ok(())
    }

    fn log_pipeline_snapshot(
        &mut self,
        trigger: &str,
        presentation: Option<viewport_state::Presentation>,
        force: bool,
    ) {
        const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(5);
        let now = Instant::now();
        if !force
            && self
                .last_freeze_dump
                .is_some_and(|last| now.duration_since(last) < COOLDOWN)
        {
            return;
        }
        self.last_freeze_dump = Some(now);
        let pres = presentation.map_or("n/a", |p| p.label());
        let active_summary = self.view.video.summary(self.view.attachment);
        let parked_summary = self.views.parked_summaries();
        let audio_summary = self.audio.summary();
        let (kb_blk, kb_unobs) = self.core.input.keyboard_blocker_counts();
        let (ime_comp, ime_pe, ime_phys) =
            crate::native_ime::diagnostic_state(self.view.viewer.surface_hwnd());
        crate::log_diagnostic(&format!(
            "client_pipeline_snapshot trigger={trigger} {} core(conn={} allow={} sw={} att={:?} arm={} foc={} sync={} fg={} geo={} vp_pend={} vp_fail={} restore={} pres={pres} kb={kb_blk}/{kb_unobs} ime={}/{}/{}) audio=[{audio_summary}] active=[{active_summary}] parked=[{parked_summary}]",
            self.telemetry.summary(),
            self.core.connected(),
            self.core.remote_allowed(),
            self.core.switching.busy(),
            self.core.attachment.as_ref().map(|a| a.id),
            self.core.input.arming(),
            self.core.input.focused(),
            self.core.input.synchronized(),
            self.core.foreground(),
            self.input_geometry_ready(),
            self.viewport.has_pending_work(),
            self.viewport.failed(),
            self.restoration.is_some(),
            u8::from(ime_comp),
            u8::from(ime_pe),
            u8::from(ime_phys),
        ));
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
            audio_session_supported: self.core.app_audio,
            microphone_attachment: crate::microphone::Microphone::attachment(&self.core),
            microphone_enabled: self.microphone.enabled(),
            microphone_session_supported: self.core.microphone_session,
            microphone_demanded: self.microphone.session_demanded(),
            microphone_capturing: self.microphone.session_capturing(),
            microphone_error: self.microphone.session_error(),
            exchange_attachment: self.core.exchange_attachment(),
            session: self.core.connection_id.and(self.core.session),
            connection: self.core.connection_id,
            connected: self.core.connected(),
            allowed,
            mapped: current,
        };
        if self.shown != current {
            // reconcile_views already released the departing HWND. A native
            // press that selected the incoming HWND—or an invisible capture
            // carrier retaining an in-flight cross-window drag—still owns its
            // local capture and pointer route.
            if self.view.selection_press.is_none() && self.view.gesture_carrier.is_none() {
                self.cancel_pointer_gesture();
            }
            self.restoration = None;
            self.recovering_picture = false;
            self.ime_unavailable = false;
            self.desktop_picture = None;
            crate::native_ime::sync(self.view.viewer.surface_hwnd(), None, None, None);
        }
        if self.shown != current || refocus || self.directory_dirty {
            if let Some(window) = current
                .and_then(SelectionTarget::window)
                .and_then(|id| self.core.windows.iter().find(|w| w.window_id == id))
                .cloned()
            {
                self.view.viewer.sync_source_frame(&window)?;
                if window.fullscreen
                    && self.view.configured
                    && self.view.modes.authoritative_local().is_none()
                {
                    self.view.viewer.sync_app_fullscreen(&window)?;
                }
                if self.core.window_mode_control
                    && !window.transient_popup
                    && !window.floating_overlay
                {
                    if window.fullscreen && self.view.modes.authoritative_local().is_none() {
                        self.view.restored_hint_maximized = None;
                        self.view.modes.accept_remote_normal();
                    } else {
                        self.view
                            .modes
                            .observe(window.mode, self.shown != current || refocus);
                        if let Some(desired_max) = self.view.restored_hint_maximized.take() {
                            match (desired_max, window.mode) {
                                (true, Some(anyremote_session::WindowMode::Maximized)) => {}
                                (true, _) => {
                                    // Keep restored maximized intent armed across
                                    // Normal, Minimized, and unknown initial mode
                                    // states; focused Normal sources promote below
                                    // before OpenStep::Configure negotiates viewport.
                                    self.view.modes.defer_local_maximize();
                                }
                                (false, Some(anyremote_session::WindowMode::Maximized)) => {
                                    self.view.modes.local(
                                        anyremote_session::WindowMode::Maximized,
                                        anyremote_session::WindowMode::Normal,
                                    );
                                }
                                (false, _) => {}
                            }
                        }
                        if self.view.modes.promote_deferred_maximize(
                            self.view.viewer.has_input_focus(),
                            self.restoration.is_some(),
                        ) {
                            self.view.layout = None;
                        }
                    }
                }
                if let Some(target) = self.viewport_target() {
                    let catalog_remote_driven = window.transient_popup || window.floating_overlay;
                    let anchor_updated = self.view.sync_popup_anchor(
                        &window,
                        &mut self.views.popup_anchors,
                        self.views.last_local_tray_anchor,
                    );
                    let needs_remote_driven_configure = catalog_remote_driven
                        && (!self.view.configured
                            || anchor_updated
                            || (window.transient_popup && !self.view.viewer.is_transient_popup())
                            || (window.floating_overlay
                                && !window.transient_popup
                                && !self.view.viewer.is_floating_overlay()));
                    if needs_remote_driven_configure {
                        let origin = if window.floating_overlay && !window.transient_popup {
                            let work = self
                                .view
                                .viewer
                                .work_area_rect()
                                .unwrap_or([0, 0, 1920, 1080]);
                            let extent = crate::viewport::local_client_extent(
                                &window,
                                self.view.viewer.window_dpi(),
                            );
                            Some(
                                self.views
                                    .related
                                    .overlay_origin(&window, &self.core, work, extent),
                            )
                        } else {
                            None
                        };
                        self.view
                            .viewer
                            .configure_mapping_at(target.attachment, &window, origin)
                            .inspect_err(|error| self.view.picture.fail(&error.to_string()))?;
                        self.view.configured = true;
                    }
                    if self.view.viewer.is_remote_driven() {
                        self.restoration = None;
                        if let Some(header) = self.view.video.header().cloned()
                            && self.view.picture.present_remote_driven(&header)
                            && self.defer_window_focus
                        {
                            if (self.view.viewer.is_transient_popup()
                                || (self.view.viewer.is_floating_overlay()
                                    && std::mem::take(&mut self.view.related_born_foreground)))
                                && !self.view.viewer.is_no_activate_overlay()
                            {
                                self.view.viewer.show_mapping();
                            } else {
                                self.view.viewer.show_background_topmost();
                            }
                        }
                    } else {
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
                                        self.view
                                            .viewer
                                            .remote_resize_target(target.attachment)
                                            .or_else(|| {
                                                self.view.viewer.local_viewport(target.attachment)
                                            }),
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
                                    if self.view.modes.suppresses_zoomed_viewport()
                                        && self.view.viewer.current_window_mode()
                                            == anyremote_session::WindowMode::Maximized
                                        && window.mode
                                            == Some(anyremote_session::WindowMode::Normal)
                                    {
                                        // Local HWND is already maximized (e.g. Decision 1-A
                                        // rebind or DeferredMaximize) while the remote window
                                        // is still Normal. Never send the zoomed client rect
                                        // to SetWindowViewport (which would stretch remote
                                        // rcNormalPosition to full-screen); negotiate the
                                        // source's current Normal extent so the initial frame
                                        // arrives and DeferredMaximize maximizes cleanly.
                                        self.view.picture.prepare();
                                        if self.view.picture.awaiting_initial_viewport()
                                            && let Some(local) = self
                                                .view
                                                .viewer
                                                .natural_source_viewport(target.attachment, &window)
                                        {
                                            self.set_viewport(0, local)?;
                                        }
                                    } else if !self.view.modes.blocks_input() {
                                        self.view.picture.prepare();
                                        self.view.viewer.retry_viewport(target.attachment);
                                    } else if self.view.modes.has_pending_local() {
                                        self.view.picture.prepare();
                                    }
                                } else {
                                    self.view.picture.prepare();
                                    self.view
                                        .viewer
                                        .configure_mapping_at(target.attachment, &window, None)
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
                }
                self.update_mapping_title(&window)?;
                if self.shown != current || refocus {
                    if !window.transient_popup && !window.floating_overlay {
                        observer(EmbeddedEvent::Presenting {
                            app_id: window.app_id,
                            app_group_id: window.app_group_id.clone(),
                            window_id: window.window_id,
                            hwnd: self.view.viewer.hwnd().0 as isize,
                        });
                    }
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
                let desktop_prefix = if crate::ui_locale().is_zh() {
                    "远程桌面"
                } else {
                    "Remote Desktop"
                };
                self.picture_title(&format!("{desktop_prefix} · {}", display.name))?;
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
            } else if self.shown.is_some() && self.view.gesture_carrier.is_none() {
                if self.views.desktop_suspend_windows
                    && views::can_suspend_for_desktop(&self.view, &self.core)
                {
                    // Keep the active ordinary mapped window visibly frozen on
                    // Origin Desktop during the 1-RTT Detach -> suspend window
                    // instead of hiding it (`SW_HIDE`) and removing its taskbar
                    // button before `reconcile_views` moves it into
                    // `desktop_suspended`.
                    self.view.viewer.end_feedback();
                } else {
                    self.view.viewer.hide_mapping();
                }
            }
            self.shown = current;
        }
        if self.last_directory.as_ref() != Some(&state) || self.directory_dirty {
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
                audio_session_supported: state.audio_session_supported,
                microphone_attachment: state.microphone_attachment,
                microphone_enabled: state.microphone_enabled,
                microphone_session_supported: state.microphone_session_supported,
                microphone_demanded: state.microphone_demanded,
                microphone_capturing: state.microphone_capturing,
                microphone_error: state.microphone_error.clone(),
                tray_icons_supported: self.core.tray_icons_supported,
                tray_icons: self.core.tray_icons.clone(),
                host_protocol_version: self.core.host_protocol_version,
                host_version: self.core.host_version.clone(),
                host_build: self.core.host_build.clone(),
            })));
            self.last_directory = Some(state);
            self.directory_dirty = false;
        }
        // Any parked window already revealed on the taskbar (e.g. minimized
        // background restore, suspended HWND reuse, or non-deferred show) must
        // publish a Ready presentation AFTER Directory has announced its
        // attachment so the shell fetches its icon/progress and removes it from
        // the unmapped preview catalog.
        if allowed {
            self.publish_visible_parked_presentations();
        }
        Ok(())
    }

    fn update_mapping_title(&self, window: &anyremote_session::WindowInfo) -> Result<()> {
        let zh = crate::ui_locale().is_zh();
        if let Some(restore) = &self.restoration {
            let status = match (zh, restore.failed) {
                (true, true) => "远端窗口未还原",
                (true, false) => "正在等待远端窗口还原",
                (false, true) => "Remote window not restored",
                (false, false) => "Waiting for remote window to restore",
            };
            return self
                .view
                .viewer
                .title(&format!("{} · {status}", window.title));
        }
        if self.viewport.failed() {
            let suffix = if zh {
                "远端布局未确认"
            } else {
                "Remote layout pending"
            };
            return self
                .view
                .viewer
                .title(&format!("{} · {suffix}", window.title));
        }
        self.picture_title(&window.title)
    }

    fn picture_title(&self, title: &str) -> Result<()> {
        let zh = crate::ui_locale().is_zh();
        let attachment = self.core.attachment.as_ref().map(|a| a.id);
        if self.recovering_picture {
            let suffix = if zh {
                "画面中断，等待恢复"
            } else {
                "Video interrupted, reconnecting"
            };
            self.view.viewer.title(&format!("{title} · {suffix}"))
        } else if self.reported_attachment != attachment || !self.input_geometry_ready() {
            let suffix = if zh {
                "正在等待画面"
            } else {
                "Waiting for video"
            };
            self.view.viewer.title(&format!("{title} · {suffix}"))
        } else if self.ime_unavailable {
            let suffix = if zh {
                "此处暂不能使用输入法"
            } else {
                "IME unavailable here"
            };
            self.view.viewer.title(&format!("{title} · {suffix}"))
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
            let desktop_prefix = if crate::ui_locale().is_zh() {
                "远程桌面"
            } else {
                "Remote Desktop"
            };
            self.picture_title(&format!("{desktop_prefix} · {}", display.name))?;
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
                Effect::NotificationPosted {
                    connection_id,
                    notification,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::NotificationPosted {
                            connection_id,
                            notification,
                        });
                    }
                }
                Effect::NotificationRemoved {
                    connection_id,
                    notification_id,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::NotificationRemoved {
                            connection_id,
                            notification_id,
                        });
                    }
                }
                Effect::NotificationActivated {
                    id,
                    connection_id,
                    notification_id,
                    window_id,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::NotificationActivated {
                            id,
                            connection_id,
                            notification_id,
                            window_id,
                        });
                    }
                }
                Effect::TrayIconActivated {
                    id,
                    connection_id,
                    icon_id,
                    anchor,
                    popup_window_id,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::TrayIconActivated {
                            id,
                            connection_id,
                            icon_id,
                            anchor,
                            popup_window_id,
                        });
                    }
                }
                Effect::MediaControlsChanged {
                    connection_id,
                    controls,
                } => {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::MediaControlsChanged {
                            connection_id,
                            controls,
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
        if update.hevc_decode_failed {
            crate::log_diagnostic(
                "HEVC runtime decode failed on client; automatically downgrading session to H.264",
            );
            self.core.downgrade_video_to_h264(Instant::now())?;
        }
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
                if crate::uac_view::take_recent_uac_foreground_handoff() {
                    self.view.viewer.show_mapping();
                } else {
                    self.view.viewer.show_background_if_hidden();
                }
            }
            self.follow_source_drag();
            if self.view.viewer.is_remote_driven()
                && let Some(header) = self.view.video.header().cloned()
                && self.view.picture.present_remote_driven(&header)
            {
                if self.defer_window_focus {
                    if (self.view.viewer.is_transient_popup()
                        || (self.view.viewer.is_floating_overlay()
                            && std::mem::take(&mut self.view.related_born_foreground)))
                        && !self.view.viewer.is_no_activate_overlay()
                    {
                        self.view.viewer.show_mapping();
                    } else {
                        self.view.viewer.show_background_topmost();
                    }
                }
                if self.observer.is_some()
                    && self.view.viewer.has_input_focus()
                    && self.core.input.focused()
                {
                    self.activate(0)?;
                }
            }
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
        if let Some(revision) = update.keyframe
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
            self.view.video.mark_keyframe_requested(revision);
        }
        Ok(())
    }
    pub(super) fn target_source_capturable(&self, target: anyremote_session::ViewTarget) -> bool {
        self.core.target_source_capturable(target)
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
        if self.view.viewer.is_remote_driven() {
            return self
                .view
                .video
                .header()
                .is_some_and(|h| Some(h.attachment) == self.view.attachment);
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

    fn launch_workspace(&self) -> Result<Option<anyremote_session::ViewerWorkspace>> {
        if !self.core.workspace_displays {
            return Ok(None);
        }
        ensure!(
            self.core.workspace_launch,
            "the remote host must be updated to prepare displays before launching"
        );
        self.view.viewer.workspace().map(Some)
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
        let workspace = if self.core.workspace_displays {
            match self.view.viewer.workspace() {
                Ok(workspace) => {
                    self.core.client_workspace_monitors = workspace.monitors.clone();
                    Some(workspace)
                }
                Err(error) => {
                    // During RDP reconnect / lock / display switch Windows can
                    // briefly report zero monitors or a changing topology. Retry
                    // automatically for native viewport events instead of failing.
                    if id == 0
                        && self.observer.is_some()
                        && self.viewport.schedule_retry(local, Instant::now())
                    {
                        self.view.parked_presentation = viewport_state::Presentation::Wait;
                        self.refresh_mapping_title()?;
                        return Ok(());
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let command = Control::SetWindowViewport {
            workspace,
            attachment: target.attachment,
            size,
            dpi: local.dpi,
        };
        if self.viewport.pending.is_some() {
            ensure!(id == 0, "another viewport command is in flight");
            self.viewport.queue(local);
            return Ok(());
        }
        if id == 0 && (self.views.layout.pending() || self.view.modes.in_flight()) {
            self.view.parked_presentation = self.viewport.defer(local);
            self.refresh_mapping_title()?;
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
                && self.observer.is_some()
                && (*mode == anyremote_session::WindowViewportMode::Adapted
                    || self.view.viewer.fixed_source_size())
            {
                let size = crate::viewport::scale(*size, request.viewport.dpi, *monitor_dpi);
                if let Some(change) = &mut self.viewport.mode_change {
                    change.native_size = Some(size);
                } else if !self.view.modes.blocks_input()
                    && !self.view.viewer.in_remote_resize()
                    && !self.view.viewer.has_resize_anchor()
                {
                    self.view
                        .viewer
                        .accept_native_size(*attachment, request.viewport, size)?;
                }
            }
            if self.observer.is_some()
                && follow.is_none()
                && (self.viewport.mode_change.is_some() || !self.view.modes.blocks_input())
            {
                let confirmed_local = self
                    .view
                    .viewer
                    .local_viewport(*attachment)
                    .unwrap_or(request.viewport);
                self.view.layout = Some(viewport_state::ConfirmedLayout {
                    floor,
                    local: confirmed_local,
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
            if self.observer.is_some() {
                crate::log_diagnostic(&format!(
                    "Mapped viewport {} rejected ({}x{} @ {} DPI): {event:?}",
                    request.target.attachment,
                    request.viewport.size[0],
                    request.viewport.size[1],
                    request.viewport.dpi,
                ));
            }
            let transient = matches!(
                event,
                ServerEvent::Error { error, .. }
                    if matches!(
                        error.code,
                        anyremote_session::ErrorCode::Busy
                            | anyremote_session::ErrorCode::StaleGeometry
                            | anyremote_session::ErrorCode::CleanupPending
                    )
            );
            if self.observer.is_some()
                && follow.is_none()
                && transient
                && self
                    .viewport
                    .schedule_retry(request.viewport, Instant::now())
            {
                self.view.parked_presentation = viewport_state::Presentation::Wait;
                self.refresh_mapping_title()?;
            } else {
                self.viewport.rejected();
                self.view.parked_presentation = viewport_state::Presentation::Wait;
                self.refresh_mapping_title()?;
            }
        }
        if let Some(latest) = follow
            && !self.view.modes.blocks_input()
        {
            return self.set_viewport(0, latest);
        }
        // A fresh picture can arrive on the media channel before the control ACK.
        self.resume_viewport()
    }

    fn flush_viewport(&mut self) -> Result<()> {
        if self.observer.is_none()
            || self.restoration.is_some()
            || self.views.layout.pending()
            || self.view.modes.in_flight()
            || self.view.modes.blocks_input()
            || self.viewport.pending.is_some()
        {
            return Ok(());
        }
        let Some(target) = self.viewport_target() else {
            return Ok(());
        };
        if let Some(queued) = self.viewport.take_ready(Instant::now()) {
            let local =
                if self.view.viewer.in_remote_resize() || self.view.viewer.has_resize_anchor() {
                    self.view
                        .viewer
                        .remote_resize_target(target.attachment)
                        .unwrap_or(queued)
                } else {
                    self.view
                        .viewer
                        .local_viewport(target.attachment)
                        .unwrap_or(queued)
                };
            return self
                .set_viewport(0, local)
                .inspect_err(|error| self.view.picture.fail(&error.to_string()));
        }
        // Reconcile any external resize (for example PowerToys FancyZones
        // auto-snapping a newly opened window) whose WM_SIZE arrived while
        // mode handshake, view switching, or parking was in progress, or a
        // remote app that adjusted its own dimensions (e.g. DPI rounding during
        // a drag) once the interaction has completely settled.
        if !self.viewport.has_pending_work()
            && !self.viewport.failed()
            && !self.view.viewer.is_app_fullscreen()
            && !self.view.viewer.is_remote_driven()
            && !self.view.viewer.fixed_source_size()
            && !self.view.viewer.in_remote_resize()
            && !self.view.viewer.has_resize_anchor()
            && let Some(live) = self.view.viewer.local_viewport(target.attachment)
            && let Some(confirmed) = self.view.layout
            && confirmed.floor.target == target
        {
            let dpi_reconverged = confirmed.local == live
                && confirmed.monitor_dpi != live.dpi
                && self
                    .core
                    .windows
                    .iter()
                    .find(|w| w.window_id == target.root)
                    .is_some_and(|w| w.monitor_dpi == live.dpi);
            let remote_drifted = confirmed.local == live
                && confirmed.monitor_dpi == live.dpi
                && !self.is_pointer_drag_active()
                && !self.core.switching.busy()
                && !self.core.view_transition()
                && self.view.selection_press.is_none()
                && !self.views.has_focus_transition()
                && self
                    .core
                    .windows
                    .iter()
                    .find(|w| w.window_id == target.root)
                    .is_some_and(|w| w.mode == Some(anyremote_session::WindowMode::Normal))
                && self.view.video.header().is_some_and(|header| {
                    confirmed.floor.admits(header)
                        && self.view.viewer.source_crop(header).size != confirmed.source_size
                        && self.view.viewer.source_crop(header).size != live.size
                });
            if confirmed.local != live || remote_drifted || dpi_reconverged {
                return self
                    .set_viewport(0, live)
                    .inspect_err(|error| self.view.picture.fail(&error.to_string()));
            }
        }
        Ok(())
    }

    fn resume_viewport(&mut self) -> Result<()> {
        let Some(header) = self.view.video.header() else {
            return Ok(());
        };
        if !self.viewport.presented(header) {
            return Ok(());
        }
        if !self.view.viewer.in_remote_resize() {
            if self.view.viewer.has_resize_anchor() {
                self.view.viewer.clear_resize_anchor();
            }
            if let Some(layout) = &mut self.view.layout
                && layout.floor.target.attachment == header.attachment
                && let Some(live) = self.view.viewer.local_viewport(header.attachment)
            {
                layout.local = live;
            }
        }
        if self.view.picture.presented(header) && self.defer_window_focus {
            if crate::uac_view::take_recent_uac_foreground_handoff() {
                self.view.viewer.show_mapping();
            } else {
                self.view.viewer.show_background_if_hidden();
            }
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
    fn physical_key_down(vk: u16) -> bool {
        // Keys consumed in WH_KEYBOARD_LL (e.g. Win / Space / Tab in Full
        // Desktop mode) never update Win32 GetKeyState / GetAsyncKeyState, so
        // consult the hook's live held-key bitmask alongside OS hardware state.
        // SAFETY: read-only physical key state query for a validated VK.
        crate::is_hook_held_key(vk) || unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
    }

    pub(super) fn reconcile_keyboard_blockers(&mut self, context: &'static str) {
        let before = self.core.input.keyboard_blocker_counts();
        if before == (0, 0) {
            return;
        }
        self.core
            .input
            .reconcile_released(|key| Self::physical_key_down(key.virtual_key));
        let after = self.core.input.keyboard_blocker_counts();
        if after != before {
            crate::log_diagnostic(&format!(
                "keyboard_blockers_reconciled context={context} blocked={}->{} unobserved={}->{}",
                before.0, after.0, before.1, after.1
            ));
        }
    }

    fn companion_modifier_vk(vk: u16) -> Option<u16> {
        match vk {
            0xa0 => Some(0xa1), // LShift <-> RShift
            0xa1 => Some(0xa0),
            0xa2 => Some(0xa3), // LCtrl <-> RCtrl
            0xa3 => Some(0xa2),
            0xa4 => Some(0xa5), // LAlt <-> RAlt
            0xa5 => Some(0xa4),
            _ => None,
        }
    }

    fn key_forwarding_ready(&self) -> bool {
        self.input_geometry_ready()
            && self.core.remote_allowed()
            && self.core.attachment.is_some()
            && !self.core.switching.busy()
            && !self.core.input.arming()
    }

    fn stale_owned_deadline(&self) -> Option<Instant> {
        self.stale_owned_since
            .map(|since| since + std::time::Duration::from_millis(80))
    }

    /// Release-only safety net for remotely owned keys whose physical `WM_KEYUP`
    /// was dropped by Windows or an IME (such as Windows' dual-Shift suppression
    /// when both Shift keys overlap). Only runs on native GUI input once no
    /// keyboard messages remain queued on this thread, after an 80 ms grace window
    /// confirming the physical key is up. Never synthesizes key-downs.
    fn reconcile_stale_owned_keys(&mut self, now: Instant) -> Result<()> {
        if !self.last_key_was_native
            || !self.core.input.has_owned_keys()
            || !self.core.input.synchronized()
            || !self.key_forwarding_ready()
        {
            self.stale_owned_since = None;
            return Ok(());
        }
        let mut queued = MSG::default();
        // SAFETY: read-only queue peek on this GUI thread for pending keyboard messages.
        let has_queued_key =
            unsafe { PeekMessageW(&mut queued, None, WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE) }
                .as_bool();
        if has_queued_key {
            self.stale_owned_since = None;
            return Ok(());
        }
        let any_physically_up = {
            let mut found = false;
            // Probe without mutating while within the grace window.
            let _ = self.core.input.reconcile_released_owned(false, |key| {
                let down = Self::physical_key_down(key.virtual_key);
                if !down {
                    found = true;
                }
                true
            });
            found
        };
        if !any_physically_up {
            self.stale_owned_since = None;
            return Ok(());
        }
        let since = *self.stale_owned_since.get_or_insert(now);
        if now.saturating_duration_since(since) < std::time::Duration::from_millis(80) {
            return Ok(());
        }
        self.stale_owned_since = None;
        let released = self
            .core
            .input
            .reconcile_released_owned(true, |key| Self::physical_key_down(key.virtual_key))?;
        if released > 0 {
            crate::log_diagnostic(&format!(
                "keyboard_reconciled_stale_owned released={released}"
            ));
            self.core.flush_keys(now)?;
        }
        Ok(())
    }

    fn key(&mut self, id: u64, raw: RawKey, forwarding: bool) -> Result<bool> {
        let native = id == 0;
        self.last_key_was_native = native;
        if native && !raw.down {
            crate::consume_hook_posted_key_up(raw.key.virtual_key);
        }
        // If a prior key-up was consumed by the OS shell (e.g. Win+Space,
        // Alt+Tab), another window, or local IME, clear any blocker that
        // Windows confirms is no longer physically held before rejecting a
        // fresh keystroke. Genuinely held modifiers remain blocked.
        if raw.down && !raw.repeat && self.core.input.has_keyboard_blockers() {
            self.reconcile_keyboard_blockers("key_down");
        }
        let forwarding = forwarding && self.key_forwarding_ready();
        let mut reconciled = 0usize;
        if raw.down && !raw.repeat {
            if self.core.input.owns_key(raw.key) {
                // A non-repeat WM_KEYDOWN for a key still tracked as owned means
                // its prior WM_KEYUP was dropped by Windows or an IME (e.g.,
                // overlapping LShift/RShift). Emit the missed release before
                // applying the fresh press instead of aborting the input epoch.
                reconciled += self
                    .core
                    .input
                    .reconcile_released_owned(forwarding, |held| {
                        !held.same_physical_key(raw.key)
                    })?;
                crate::log_diagnostic(&format!(
                    "keyboard_reconciled_duplicate_down vk=0x{:02x} scan=0x{:02x}",
                    raw.key.virtual_key, raw.key.scan_code
                ));
            }
            if native && self.core.input.has_owned_keys() {
                // Synchronous GetKeyState reflects the thread message stream (so
                // a still-queued Shift UP after fast Shift+A remains < 0); only
                // release owned keys that BOTH GetKeyState and GetAsyncKeyState
                // confirm are no longer down.
                reconciled += self
                    .core
                    .input
                    .reconcile_released_owned(forwarding, |held| {
                        if held.same_physical_key(raw.key) {
                            return true;
                        }
                        Self::physical_key_down(held.virtual_key)
                            // SAFETY: read-only thread state query for a validated VK.
                            || unsafe { GetKeyState(i32::from(held.virtual_key)) < 0 }
                    })?;
            }
        }
        match self.core.input.observe(id, raw, forwarding) {
            Ok(mut emitted) => {
                if !raw.down
                    && native
                    && self.core.input.has_owned_keys()
                    && let Some(companion) = Self::companion_modifier_vk(raw.key.virtual_key)
                {
                    // Windows suppresses the first WM_KEYUP when both Left and
                    // Right Shift (or Ctrl/Alt) overlap. When one side releases,
                    // immediately release the companion side if it is physically up.
                    let companion_released =
                        self.core
                            .input
                            .reconcile_released_owned(forwarding, |held| {
                                if held.virtual_key != companion {
                                    return true;
                                }
                                // SAFETY: read-only thread and hardware key queries.
                                unsafe {
                                    GetKeyState(i32::from(companion)) < 0
                                        || GetAsyncKeyState(i32::from(companion)) < 0
                                }
                            })?;
                    if companion_released > 0 {
                        crate::log_diagnostic(&format!(
                            "keyboard_reconciled_companion_modifier vk=0x{companion:02x}"
                        ));
                        reconciled += companion_released;
                    }
                }
                if reconciled > 0 {
                    emitted = true;
                }
                if emitted {
                    self.core.flush_keys(Instant::now())?;
                } else if forwarding
                    && raw.down
                    && !raw.repeat
                    && self.core.input.has_keyboard_blockers()
                {
                    let (blk, unobs) = self.core.input.keyboard_blocker_counts();
                    crate::log_diagnostic(&format!(
                        "keyboard_key_blocked vk=0x{:02x} scan=0x{:02x} blocked={blk} unobserved={unobs}",
                        raw.key.virtual_key, raw.key.scan_code
                    ));
                }
                if !emitted && id != 0 {
                    self.emit(
                        json!({"event":"input_ignored","id":id,"synchronized":self.core.input.synchronized(),"epoch":self.core.input.epoch()}),
                    )?;
                }
                Ok(emitted)
            }
            Err(error) => {
                crate::log_diagnostic(&format!(
                    "keyboard_observe_error vk=0x{:02x} down={} repeat={} err={error:#}",
                    raw.key.virtual_key, raw.down, raw.repeat
                ));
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
        if self
            .core
            .send_pointer(vec![id], mapping, pointer, Instant::now())?
            .is_none()
            && id != 0
        {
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
                let workspace = self.launch_workspace()?;
                self.core.control(
                    id,
                    Control::LaunchApp {
                        launcher_id,
                        workspace,
                    },
                    now,
                )?;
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
            } => {
                self.key(
                    id,
                    RawKey::from_win32_message(message, virtual_key, lparam.try_into()?)?,
                    true,
                )?;
            }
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
        match &incoming {
            Incoming::Select { .. } => {
                self.views.resume = Default::default();
                self.views.suspended.clear();
                self.forget_selection_presses();
            }
            Incoming::DesktopAction {
                action: crate::DesktopAction::ReturnLocal(_),
                ..
            } => {
                self.views.resume = Default::default();
                self.views.suspended.clear();
                self.views.desktop_suspend_windows = false;
                self.views.desktop_suspended.clear();
                self.forget_selection_presses();
            }
            Incoming::View { action, .. } => {
                self.views.resume.apply_view_action(*action, &self.core);
                self.forget_selection_presses();
            }
            Incoming::DesktopAction { action, .. } if action.is_launch() => {
                self.forget_selection_presses();
            }
            _ => {}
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
                    && if target.window().is_some() {
                        self.view.picture.focusable_window_generation(generation)
                    } else {
                        self.view.picture.ready_generation() == Some(generation)
                            && !self.core.switching.busy()
                            && !self.core.input_view_changing()
                            && self
                                .view
                                .picture
                                .ready_display(self.current_desktop_picture())
                    };
                let display_request = match &focus {
                    crate::embedded::FocusAction::Display(display) => {
                        Some((display.anchor, display.preferred_monitor))
                    }
                    crate::embedded::FocusAction::Window(_) => None,
                };
                let mut entered_monitor: Option<(u64, [i32; 4])> = None;
                let result = focus
                    .activate(ready, self.view.viewer.hwnd().0 as isize)
                    .and_then(|activate| {
                        if activate {
                            if let Some((anchor, preferred)) = display_request {
                                let bounds = self
                                    .view
                                    .viewer
                                    .enter_desktop_fullscreen_on(anchor, preferred)
                                    .map_err(|e| format!("无法全屏显示远程桌面：{e}"))?;
                                if let Some(display_id) = target.display() {
                                    entered_monitor = Some((display_id, bounds));
                                }
                            }
                            self.view.viewer.show_mapping();
                        }
                        Ok(())
                    });
                if let Some(observer) = &self.observer {
                    if let Some((display_id, monitor_bounds)) = entered_monitor {
                        observer(EmbeddedEvent::DesktopMonitorChanged {
                            display_id,
                            monitor_bounds,
                        });
                    }
                    observer(EmbeddedEvent::Reply { id, result });
                }
            }
            Incoming::ConfigureSessionAudio { allowed } => {
                self.audio.set_speaker_allowed(allowed);
                self.directory_dirty = true;
            }
            Incoming::ConfigureSessionMicrophone { allowed, device_id } => {
                self.microphone.configure_session(allowed, device_id);
                self.directory_dirty = true;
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
            Incoming::HintWindowPlacement {
                window_id,
                placement,
            } => {
                self.views.placement_hints.insert(window_id, placement);
            }
            Incoming::SetDesktopWindowSuspend { active } => {
                self.views.desktop_suspend_windows = active;
            }
            Incoming::SweepDesktopSuspended => {
                self.views.desktop_suspend_windows = false;
                self.views.desktop_suspended.clear();
            }
            Incoming::DropDesktopSuspendedWindow { window_id } => {
                self.views.desktop_suspended.remove(&window_id);
            }
            Incoming::HintPopupAnchor { window_id, anchor } => {
                self.views.popup_anchors.insert(window_id, anchor);
                if let Some(window) = self
                    .core
                    .windows
                    .iter()
                    .find(|w| w.window_id == window_id)
                    .cloned()
                {
                    let slot = if self.view.window_id == Some(window_id) {
                        Some(&mut self.view)
                    } else {
                        self.views
                            .parked
                            .values_mut()
                            .find(|slot| slot.window_id == Some(window_id))
                    };
                    if let Some(slot) = slot
                        && slot.configured
                        && let Some(att) = slot.attachment
                        && slot.sync_popup_anchor(
                            &window,
                            &mut self.views.popup_anchors,
                            self.views.last_local_tray_anchor,
                        )
                        && let Err(error) = slot.viewer.configure_mapping(att, &window)
                    {
                        crate::log_diagnostic(&format!(
                            "Failed to apply popup anchor hint for window {window_id}: {error}"
                        ));
                    }
                }
            }
            Incoming::HintLocalTrayAnchor { local } => {
                self.views.last_local_tray_anchor = Some((local, Instant::now()));
            }
            Incoming::ConfigureAutoMapIgnoredApps { apps } => {
                self.views
                    .related
                    .set_ignored_apps(&self.core, apps.into_iter().collect());
            }
            Incoming::ApplyWindowPlacements {
                connection_id,
                placements,
            } => {
                self.suppress_position_report_until = None;
                if self.core.connection_id == Some(connection_id) && self.core.remote_allowed() {
                    let mut mode_changed = false;
                    for (window_id, placement) in placements {
                        if let Some(slot) = self.views.desktop_suspended.get_mut(&window_id) {
                            if slot
                                .viewer
                                .apply_saved_placement(placement.bounds, placement.maximized)
                                .is_ok()
                                && let Some(pos) = slot.viewer.position()
                            {
                                slot.last_reported_placement =
                                    Some(crate::embedded::MappedWindowPlacement {
                                        bounds: pos.bounds,
                                        maximized: pos.maximized,
                                        minimized: pos.minimized,
                                    });
                            }
                            continue;
                        }
                        if self.core.is_desktop() {
                            continue;
                        }
                        let is_active = self.view.window_id == Some(window_id);
                        let slot = if is_active {
                            Some(&mut self.view)
                        } else {
                            self.views
                                .parked
                                .values_mut()
                                .find(|s| s.window_id == Some(window_id))
                        };
                        let Some(slot) = slot else {
                            continue;
                        };
                        if let Ok(changed) = slot
                            .viewer
                            .apply_saved_placement(placement.bounds, placement.maximized)
                        {
                            if let Some(pos) = slot.viewer.position() {
                                slot.last_reported_placement =
                                    Some(crate::embedded::MappedWindowPlacement {
                                        bounds: pos.bounds,
                                        maximized: pos.maximized,
                                        minimized: pos.minimized,
                                    });
                            }
                            if let Some((old_mode, new_mode)) = changed
                                && self.core.window_mode_control
                            {
                                mode_changed = true;
                                if new_mode == anyremote_session::WindowMode::Maximized {
                                    slot.modes.defer_local_maximize();
                                    if is_active
                                        && slot.modes.promote_deferred_maximize(
                                            slot.viewer.has_input_focus(),
                                            self.restoration.is_some(),
                                        )
                                    {
                                        slot.layout = None;
                                    }
                                } else {
                                    slot.modes.local(old_mode, new_mode);
                                }
                            }
                        }
                    }
                    if mode_changed {
                        self.sync_window_modes()?;
                    }
                }
            }
            Incoming::View {
                id,
                connection_id,
                action,
                background_restore,
            } => {
                if let crate::core::ViewAction::Close(attachment) = action
                    && self.core.connection_id == Some(connection_id)
                {
                    if let Some(wid) = self
                        .core
                        .retained
                        .get(&attachment)
                        .and_then(|a| a.target.window_id())
                    {
                        self.views.background_restores.remove(&wid);
                    }
                    self.views.related.closing(&self.core, attachment);
                }
                if self.views.deferred_api_view.is_some() {
                    if let Some(observer) = &self.observer {
                        observer(EmbeddedEvent::Reply {
                            id,
                            result: Err("another view operation is in progress".to_owned()),
                        });
                    }
                } else if matches!(
                    action,
                    crate::core::ViewAction::Select(_) | crate::core::ViewAction::OpenWindow(_)
                ) && self.core.remote_allowed()
                    && self.core.connection_id == Some(connection_id)
                    && !self.core.duplicate(id)
                    && (self.core.switching.busy()
                        || self.core.view_transition()
                        || self.host_view_busy())
                {
                    self.defer_api_view(id, connection_id, action, background_restore);
                } else {
                    if background_restore
                        && let crate::core::ViewAction::OpenWindow(window_id) = action
                    {
                        self.views.background_restores.insert(window_id);
                    }
                    if let Err(error) =
                        self.core
                            .request_view(id, connection_id, action, Instant::now())
                    {
                        if background_restore
                            && let crate::core::ViewAction::OpenWindow(window_id) = action
                        {
                            self.views.background_restores.remove(&window_id);
                        }
                        if let Some(observer) = &self.observer {
                            observer(EmbeddedEvent::Reply {
                                id,
                                result: Err(error.to_string()),
                            });
                        }
                    }
                }
            }
            Incoming::DesktopAction {
                id,
                connection_id,
                action,
            } => {
                let workspace = if action.is_launch() {
                    self.launch_workspace()
                } else {
                    Ok(None)
                };
                if let Err(error) = workspace.and_then(|workspace| {
                    self.core
                        .desktop_action(id, connection_id, action, workspace, Instant::now())
                }) && let Some(observer) = &self.observer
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
                if matches!(intent, EmbeddedIntent::OpenDisplay(_)) {
                    self.views.background_restores.clear();
                }
                self.reject_deferred_api_view("a newer view selection replaced this request");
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
                if self.observer.is_some() {
                    self.log_pipeline_snapshot("disconnect", None, true);
                }
                self.view.viewer.end_feedback();
                self.view.viewer.reset_remote_cursor();
                self.views.reset_remote_cursor();
                self.pending_hover = None;
                self.hover_lane.clear();
                self.last_sent_hover = None;
                self.pending_hover_wheel = None;
                self.hover_wheel_lane.clear();
                self.pending_focused_move = None;
                self.focused_move_lane.clear();
                self.last_sent_focused_move = None;
                self.pending_focused_wheel = None;
                self.focused_wheel_lane.clear();
                self.transient_popup_focused = false;
                self.caption_menu = None;
                self.diag_wire = None;
                self.diag_flush_at = None;
                self.pending_topology_notify_at = None;
                self.suppress_position_report_until = None;
                self.reject_deferred_api_view(reason.clone());
                self.views.layout = Default::default();
                self.views.occlusion = Default::default();
                self.views.resume = Default::default();
                self.views.suspended.clear();
                self.views.desktop_suspend_windows = false;
                self.views.desktop_suspended.clear();
                let ignored = self.views.related.ignored_apps().clone();
                self.views.related = Default::default();
                self.views.related.set_ignored_apps(&self.core, ignored);
                self.views.last_local_tray_anchor = None;
                self.views.background_restores.clear();
                self.ime.reset();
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
                    let resume_pending = self.views.resume.has_pending();
                    self.remember_related_anchor(&event);
                    self.views.related.observe_with_resume(
                        &self.core,
                        &event,
                        resume_pending,
                        Instant::now(),
                    );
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
                if let ServerEvent::CursorChanged { shape, .. } = &*event {
                    self.view.viewer.set_remote_cursor(shape);
                    self.views.set_remote_cursor(shape);
                }
                if let Some(id) = event.request_id().map(|id| id.get()) {
                    self.hover_lane.acknowledge(id);
                    self.hover_wheel_lane.acknowledge(id);
                    self.focused_move_lane.acknowledge(id);
                    self.focused_wheel_lane.acknowledge(id);
                }
                if embedded {
                    self.restore_reply(&event);
                    self.window_mode_reply(&event)?;
                    self.views.layout.reply(&event)?;
                    self.views.occlusion.reply(&event);
                    self.hit_reply(&event)?;
                    self.observe_pointer(&event)?;
                    if self.ime.rejected_write(&event) {
                        self.ime_unavailable = true;
                        self.refresh_mapping_title()?;
                    }
                    self.ime.server_at(&event, Instant::now());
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
                        | TrayIcons { .. }
                        | TrayIconsChanged { .. }
                );
                let is_welcome = matches!(&*event, ServerEvent::Welcome { .. });
                let is_desktop_ready = matches!(&*event, InputDesktopReady { .. });
                let desktop_prune_closed = match &*event {
                    ServerEvent::WindowClosed { window_id } => Some(*window_id),
                    ServerEvent::WindowChanged { window, .. }
                        if !window.visible && !window.minimized =>
                    {
                        Some(window.window_id)
                    }
                    _ => None,
                };
                let desktop_prune_catalog = matches!(&*event, ServerEvent::Windows { .. });
                if self.diag_wire.is_some()
                    && event.request_id().map(|id| id.get()) == self.diag_wire
                    && matches!(
                        &*event,
                        ServerEvent::ClientDiagnosticsRecorded { .. } | ServerEvent::Error { .. }
                    )
                {
                    self.diag_wire = None;
                }
                if embedded
                    && let ServerEvent::Error {
                        attachment: Some(id),
                        error,
                        ..
                    } = &*event
                    && matches!(
                        error.code,
                        anyremote_session::ErrorCode::StaleGeometry
                            | anyremote_session::ErrorCode::CleanupPending
                            | anyremote_session::ErrorCode::Busy
                    )
                    && self.views.native_selection == Some(*id)
                    && self.views.parked_has_input_focus(*id)
                    && self.views.native_selection_retries < 4
                {
                    self.views.native_selection_retries += 1;
                    self.views.focus_request = Some(*id);
                }
                self.core.server(*event, Instant::now())?;
                if embedded {
                    if let Some(wid) = desktop_prune_closed {
                        self.views.prune_desktop_suspended_closed(wid);
                    }
                    if desktop_prune_catalog {
                        self.views.prune_desktop_suspended_catalog(&self.core);
                    }
                }
                if is_welcome {
                    viewer::set_pointer_input_enabled(self.core.pointer_input);
                }
                if embedded && is_desktop_ready {
                    self.views.related.on_desktop_ready(
                        &self.core,
                        self.views.resume.has_pending(),
                        Instant::now(),
                    );
                }
            }
            Incoming::DragFeedback(packet) => {
                if let Err(error) = self.view.viewer.feedback(&packet) {
                    self.view.viewer.end_feedback();
                    self.error(0, "drag_feedback", format!("{error:#}"))?;
                }
            }
            Incoming::MediaError(error) => {
                // An unidentifiable stream error cannot be attributed to the selected window.
                // Rate-limit diagnostic emission so transient QUIC stream-reset bursts
                // cannot stall the GUI thread on synchronous log flushes.
                const MEDIA_ERROR_LOG_INTERVAL: std::time::Duration =
                    std::time::Duration::from_secs(5);
                let now = Instant::now();
                let emit_now = self
                    .last_media_error_log
                    .is_none_or(|last| now.duration_since(last) >= MEDIA_ERROR_LOG_INTERVAL);
                if emit_now {
                    let suppressed = std::mem::take(&mut self.suppressed_media_errors);
                    self.last_media_error_log = Some(now);
                    if suppressed > 0 {
                        self.error(
                            0,
                            "media",
                            format!("{error} (+{suppressed} suppressed in last 5s)"),
                        )?;
                    } else {
                        self.error(0, "media", error)?;
                    }
                    if self.observer.is_some() {
                        self.log_pipeline_snapshot("media_error", None, true);
                    }
                } else {
                    self.suppressed_media_errors = self.suppressed_media_errors.saturating_add(1);
                }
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
                if self.input_geometry_ready() && !self.core.is_desktop() {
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
            viewer::Event::Key(raw) => self.native_key(raw)?,
            viewer::Event::PassiveFocus => return self.native(viewer::Event::Focus(true)),
            viewer::Event::Focus(focused) => {
                self.core.input.focus(focused);
                if focused {
                    self.view.modes.rearm_deferred_maximize_on_focus();
                    if self.core.window_mode_control
                        && !self.core.is_desktop()
                        && self.view.modes.promote_deferred_maximize(
                            self.view.viewer.has_input_focus(),
                            self.restoration.is_some(),
                        )
                    {
                        self.view.layout = None;
                    }
                    if self.view.viewer.is_transient_popup() {
                        self.transient_popup_focused = true;
                    }
                    self.reconcile_keyboard_blockers("focus");
                    let swallows_shell = self.view.viewer.swallows_local_shell_keys();
                    // SAFETY: snapshot only blocks held keys whose release can actually
                    // reach Keyboard::observe (excluding generic modifier aliases, IME
                    // protocol VKs, and local shell Win keys in mapped-window mode).
                    let held = (8u16..=254)
                        .filter(|key| should_block_focus_held_vk(*key, swallows_shell))
                        .filter(|key| unsafe { GetAsyncKeyState(i32::from(*key)) } < 0)
                        .collect::<Vec<_>>();
                    self.core.input.block_held(held);
                    if self.core.remote_allowed()
                        && self.core.attachment.is_some()
                        && !self.core.switching.busy()
                    {
                        if self.observer.is_some()
                            && !self.view.viewer.is_remote_driven()
                            && self.viewport.failed()
                            && self.restoration.is_none()
                            && !self.view.modes.blocks_input()
                            && let Some(target) = self.viewport_target()
                        {
                            self.view.viewer.retry_viewport(target.attachment);
                        }
                        self.activate(0)?;
                    }
                } else {
                    self.caption_menu = None;
                    self.abandon_pointer_gesture()?;
                    if self.observer.is_some()
                        && self.view.viewer.is_transient_popup()
                        && !self.view.viewer.is_no_activate_overlay()
                        && self.transient_popup_focused
                    {
                        self.transient_popup_focused = false;
                        if let Some(id) = self.view.attachment {
                            self.views.close_requests.insert(id);
                        }
                    }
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
                if self.core.window_mode_control && self.view.attachment == Some(attachment) {
                    self.view.modes.local(previous, current);
                    self.cancel_pointer_gesture();
                    self.view.picture.prepare();
                    self.view.layout = None;
                    if self
                        .viewport_target()
                        .is_some_and(|t| t.attachment == attachment)
                    {
                        self.core.release(Instant::now())?;
                    }
                }
            }
            viewer::Event::Viewport {
                attachment,
                current,
            } => {
                if !self.view.viewer.is_remote_driven()
                    && self.restoration.is_none()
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
                // Focus loss and capture transfer can arrive in either order,
                // and a screenshot tool may cause only one of them. Both end
                // the same local contact; release only input which really
                // reached the remote side, and make repeated events harmless.
                self.abandon_pointer_gesture()?;
            }
            viewer::Event::DismissPopup => {
                if self.observer.is_some()
                    && self.view.viewer.is_transient_popup()
                    && let Some(id) = self.view.attachment
                {
                    self.transient_popup_focused = false;
                    self.views.close_requests.insert(id);
                }
            }
            viewer::Event::Close | viewer::Event::Unmap => self.running = false,
            event => self.native_pointer(event)?,
        }
        self.apply_effects()
    }
    fn flush_pointer(&mut self) -> Result<()> {
        self.check_pointer_route()?;
        if !self.core.remote_allowed() || !self.input_geometry_ready() {
            return self.apply_effects();
        }
        self.replay_pending_touch_pen()?;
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
                PointerEffect::Key(raw) => {
                    self.key(0, raw, self.core.foreground())?;
                }
                PointerEffect::Send(command) => {
                    self.core
                        .send_planned_pointer(vec![0], command, Instant::now())?;
                }
                PointerEffect::BeginClick { point, button } => {
                    self.begin_click(0, point, button)?
                }
                PointerEffect::FlushKeys => self.core.flush_keys(Instant::now())?,
                PointerEffect::Release(reason) => {
                    if self.observer.is_some() && reason == "activation_timeout" {
                        self.log_pipeline_snapshot("activation_timeout", None, true);
                    }
                    self.core.release(Instant::now())?;
                    self.error(0, reason, "input handshake cancelled; held input released")?;
                }
            }
        }
        self.finish_source_activation()?;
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
    let diag_cursor = crate::diagnostic_head_seq();
    let local_hevc_decoder = !arguments.software
        && decoder_options.backend == DecoderBackend::D3d11
        && anyremote_windows_video::probe_d3d11_decoder(
            device.clone(),
            anyremote_windows_video::VideoCodec::Hevc,
        );
    crate::log_diagnostic(&format!(
        "client HEVC D3D11 decoder probe: available={local_hevc_decoder}"
    ));
    let mut startup = startup;
    let placement_resolver = startup.as_mut().and_then(|s| s.placement_resolver.take());
    let views = Views::new(
        device.clone(),
        decoder_options.clone(),
        events.wake.clone(),
        placement_resolver,
    );
    let video = VideoView::new(device, decoder_options, frames.clone(), events.wake.clone())?;
    let audio = crate::playback::Output::new(events.wake.clone());
    let (network, worker, telemetry) = network::start(
        arguments.address,
        arguments.identity,
        events.clone(),
        views.routes.clone(),
        audio.receiver(),
    )?;
    if arguments.stdio {
        stdin(events.clone())?;
    }
    let mut core = ClientCore::new(arguments.attach);
    core.local_hevc_decoder = local_hevc_decoder;
    let mut client = Client {
        core,
        exchange: None,
        ime: crate::ime::Ime::default(),
        view: ViewSlot {
            video,
            viewer,
            frames,
            attachment: None,
            window_id: None,
            last_reported_placement: None,
            restored_hint_maximized: None,
            gesture_carrier: None,
            layout: None,
            parked_presentation: viewport_state::Presentation::Unrestricted,
            picture: Default::default(),
            selection_press: None,
            configured: false,
            background_once: false,
            reopening_background: false,
            related_foreground_once: false,
            related_born_foreground: false,
            related_dragging: false,
            focus_after_drag: false,
            modes: Default::default(),
        },
        views,
        audio,
        microphone: Default::default(),
        wake: events.wake.clone(),
        audio_enabled: arguments.audio,
        network,
        telemetry,
        last_user_activity: None,
        last_freeze_dump: None,
        thread_id,
        last_status: String::new(),
        running: true,
        defer_window_focus: startup.as_ref().is_some_and(|s| s.defer_window_focus),
        observer,
        shown: None,
        desktop_picture: None,
        reported_attachment: None,
        pointer_route: PointerRoute::Direct,
        released_input: None,
        recent_client_hit: None,
        caption_snap: None,
        caption_menu: None,
        pending_touch_replay: std::collections::VecDeque::new(),
        mapped_input: Default::default(),
        viewport: ViewportState::default(),
        restoration: None,
        drag: Default::default(),
        recovering_picture: false,
        ime_unavailable: false,
        pending_hover: None,
        hover_lane: Default::default(),
        last_sent_hover: None,
        pending_hover_wheel: None,
        hover_wheel_lane: Default::default(),
        pending_focused_move: None,
        focused_move_lane: Default::default(),
        last_sent_focused_move: None,
        pending_focused_wheel: None,
        focused_wheel_lane: Default::default(),
        transient_popup_focused: false,
        last_media_error_log: None,
        suppressed_media_errors: 0,
        diag_cursor,
        diag_wire: None,
        diag_flush_at: None,
        last_key_was_native: false,
        stale_owned_since: None,
        pending_topology_notify_at: None,
        suppress_position_report_until: None,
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
    let _occlusion_hook = client
        .observer
        .is_some()
        .then(viewer::occlusion::Hook::install);
    let pump = Rc::new(RefCell::new(ViewerPump {
        client,
        events: event_receiver,
        stop,
        failure: None,
    }));
    let modal = pump.clone();
    let handler = viewer::ModalService::install(move || modal.try_borrow_mut().ok()?.service());
    let result = (|| -> Result<()> {
        // Reusable high-resolution waitable timer so short deadlines (such as
        // 8 ms / 125 Hz Precision Touchpad scroll coalescing) fire accurately
        // instead of quantizing to Windows's 15.625 ms default timer tick.
        struct HighResTimer(Option<windows::Win32::Foundation::HANDLE>);
        impl HighResTimer {
            fn new() -> Self {
                use windows::Win32::System::Threading::{
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
                };
                // SAFETY: unnamed manual-reset high-res waitable timer owned by this loop.
                let handle = unsafe {
                    CreateWaitableTimerExW(
                        None,
                        None,
                        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                        TIMER_ALL_ACCESS.0,
                    )
                    .ok()
                };
                Self(handle)
            }
            fn wait(
                &self,
                timeout_ms: u32,
                extra_handles: &[windows::Win32::Foundation::HANDLE],
            ) -> Result<Option<windows::Win32::Foundation::HANDLE>> {
                use windows::Win32::{
                    Foundation::{HANDLE, WAIT_OBJECT_0},
                    System::Threading::SetWaitableTimer,
                };
                if let Some(handle) = self.0
                    && timeout_ms > 0
                    && timeout_ms <= 60
                {
                    let due_100ns = -(i64::from(timeout_ms) * 10_000);
                    // SAFETY: `handle` is live for the duration of this wait.
                    let armed = unsafe {
                        SetWaitableTimer(handle, &due_100ns, 0, None, None, false).is_ok()
                    };
                    if armed {
                        let mut handles: Vec<HANDLE> =
                            Vec::with_capacity(1 + extra_handles.len().min(62));
                        handles.push(handle);
                        for &extra in extra_handles.iter().take(62) {
                            if !handles.contains(&extra) {
                                handles.push(extra);
                            }
                        }
                        // SAFETY: timer and swapchain waitables are live on this GUI thread.
                        let wait = unsafe {
                            MsgWaitForMultipleObjectsEx(
                                Some(&handles),
                                u32::MAX,
                                QS_ALLINPUT,
                                MWMO_INPUTAVAILABLE,
                            )
                        };
                        ensure!(
                            wait != WAIT_FAILED,
                            "viewer high-res timer message wait failed"
                        );
                        if wait.0 > WAIT_OBJECT_0.0
                            && wait.0 < WAIT_OBJECT_0.0 + handles.len() as u32
                        {
                            return Ok(Some(handles[(wait.0 - WAIT_OBJECT_0.0) as usize]));
                        }
                        return Ok(None);
                    }
                }
                if !extra_handles.is_empty() {
                    let slice = &extra_handles[..extra_handles.len().min(63)];
                    // SAFETY: swapchain waitables belong to live presenters on this GUI thread.
                    let wait = unsafe {
                        MsgWaitForMultipleObjectsEx(
                            Some(slice),
                            timeout_ms,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        )
                    };
                    ensure!(wait != WAIT_FAILED, "viewer waitable present wait failed");
                    if let Some(idx) = wait.0.checked_sub(WAIT_OBJECT_0.0)
                        && (idx as usize) < slice.len()
                    {
                        return Ok(Some(slice[idx as usize]));
                    }
                    return Ok(None);
                }
                ensure!(
                    // SAFETY: no handle array; posted messages wake the GUI thread.
                    unsafe {
                        MsgWaitForMultipleObjectsEx(
                            None,
                            timeout_ms,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        )
                    } != WAIT_FAILED,
                    "viewer message wait failed"
                );
                Ok(None)
            }
        }
        impl Drop for HighResTimer {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    // SAFETY: owned handle closed once after wait loop exits.
                    let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                }
            }
        }
        let high_res_timer = HighResTimer::new();
        let mut present_waitables = Vec::new();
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
            present_waitables.clear();
            {
                let p = pump.borrow();
                p.client
                    .view
                    .video
                    .waitable_present_handles(&mut present_waitables);
                p.client
                    .views
                    .waitable_present_handles(&mut present_waitables);
            }
            if let Some(signaled) = high_res_timer.wait(timeout, &present_waitables)? {
                let mut p = pump.borrow_mut();
                if !p.client.view.video.mark_present_waitable_signaled(signaled) {
                    p.client.views.mark_present_waitable_signaled(signaled);
                }
            }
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
                crate::log_diagnostic(&format!("viewer pump fatal error: {error:#}"));
                self.failure = Some(error);
                None
            }
        }
    }

    fn poll(&mut self) -> Result<u32> {
        let client = &mut self.client;
        for (owner, event) in viewer::drain_routed() {
            if matches!(
                event,
                viewer::Event::Key(_)
                    | viewer::Event::Move(_)
                    | viewer::Event::Button(..)
                    | viewer::Event::Wheel(..)
                    | viewer::Event::Pointer(_)
                    | viewer::Event::Focus(true)
                    | viewer::Event::Ime(..)
            ) {
                client.last_user_activity = Some(Instant::now());
            }
            if let Err(error) = client.native_for_view(owner, event) {
                client.error(0, "native_input", format!("{error:#}"))?;
            }
            // A failed adapter operation can still queue required cleanup.
            client.apply_effects()?;
        }
        client.reconcile_stale_owned_keys(Instant::now())?;
        for _ in 0..128 {
            match self.events.try_recv() {
                Ok(event) => client.incoming(event)?,
                Err(_) => break,
            }
        }
        client.flush_view_requests()?;
        client.sync_window_modes()?;
        client.flush_viewport()?;
        client.apply_effects()?;
        let attachment = (client.core.remote_allowed() && !client.core.switching.busy())
            .then_some(client.core.attachment.as_ref())
            .flatten();
        let live_modal_resize = client.view.viewer.in_live_resize()
            && client.restoration.is_none()
            && client.viewport.mode_change.is_none();
        let presentation = if client.observer.is_some()
            && !live_modal_resize
            && !client.view.viewer.is_remote_driven()
        {
            client
                .viewport
                .presentation_for(attachment.map(|a| a.target), client.restoration.is_some())
        } else {
            viewport_state::Presentation::Unrestricted
        };
        let desktop_paused = attachment.is_some_and(|a| {
            a.target.window_id().is_none() && client.views.occlusion.sent.contains(&a.id)
        });
        let source_capturable =
            !desktop_paused && attachment.is_none_or(|a| client.target_source_capturable(a.target));
        client.view.video.set_source_capturable(source_capturable);
        let update = client
            .view
            .video
            .tick(attachment, &client.view.viewer, presentation)
            .inspect_err(|error| client.view.picture.fail(&error.to_string()))?;
        if update.presented && client.viewport.mode_change.is_some() {
            client.sync_window_modes()?;
        }
        client.apply_video(update)?;
        let parked_ready = client.tick_parked()?;
        client.flush_selection_press()?;
        client.expire_caption_menu()?;
        client.flush_pointer()?;
        client.flush_focused_move()?;
        client.flush_focused_wheel()?;
        client.flush_hover()?;
        client.flush_hover_wheel()?;
        // Poll may have armed keyboard input on a static frame. Deliver keys
        // waiting on that transition even when no more native events arrive.
        if client
            .view
            .selection_press
            .as_ref()
            .is_some_and(viewer::SelectionPress::starts_with_key)
        {
            client.flush_selection_press()?;
        }
        if client
            .pending_topology_notify_at
            .is_some_and(|at| Instant::now() >= at)
        {
            client.pending_topology_notify_at = None;
            if let Some(observer) = client.observer.clone()
                && let Some(connection_id) = client.core.connection_id
                && client.core.remote_allowed()
                && !client.core.is_desktop()
            {
                client.suppress_position_report_until =
                    Some(Instant::now() + std::time::Duration::from_millis(400));
                observer(EmbeddedEvent::DisplayTopologyChanged { connection_id });
            }
        }
        client.sync_mapped_layout()?;
        client.report_mapped_positions();
        client.sync_window_occlusion()?;
        client.finish_caption_snap();
        client.sync_ime()?;
        client.refresh_status();
        if client.observer.is_some() {
            client.audio.maybe_log_stats(Instant::now());
            let max_dec = client
                .view
                .video
                .decode_busy_ms()
                .into_iter()
                .chain(client.views.max_decode_busy_ms())
                .max();
            if max_dec.is_some_and(|ms| ms >= 1500) {
                client.log_pipeline_snapshot("decode_stall", Some(presentation), false);
            } else if client.core.remote_allowed()
                && !desktop_paused
                && !client.core.switching.busy()
                && client.view.attachment.is_some()
                && (!client.view.viewer.is_remote_driven() || !client.input_geometry_ready())
                && client
                    .last_user_activity
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10))
                && client
                    .view
                    .video
                    .ms_since_present()
                    .is_some_and(|ms| ms >= 3000)
            {
                client.log_pipeline_snapshot("video_stall", Some(presentation), false);
            }
        }
        if !client.running {
            return Ok(u32::MAX);
        }
        if client.observer.is_some() {
            // Creating a replacement HWND can enqueue its initial viewport
            // after this pump drained native input. The host cannot accept
            // another Attach while negotiating that viewport.
            let viewport_pending =
                viewer::has_pending_viewport_events() || client.viewport.has_pending_work();
            client
                .views
                .resume
                .advance(&mut client.core, viewport_pending)?;
            if !client.views.resume.has_pending() && !client.views.suspended.is_empty() {
                client.views.suspended.clear();
            }
            let drag_active = client.is_pointer_drag_active();
            let related_blocked = if drag_active {
                client.viewport.has_pending_work()
                    || !matches!(
                        client.pointer_route,
                        PointerRoute::Mapped(_) | PointerRoute::Source(_) | PointerRoute::Direct
                    )
            } else {
                viewport_pending
            };
            if !related_blocked
                && !client.views.resume.has_pending()
                && client.views.close_requests.is_empty()
                && client.views.deferred_api_view.is_none()
                && client.released_input.is_none()
            {
                client.views.related.advance_with_drag(
                    &mut client.core,
                    drag_active,
                    Instant::now(),
                )?;
            }
        }
        client.flush_client_diagnostics()?;
        client.core.timeout(Instant::now())?;
        client.apply_effects()?;
        let deadline = [
            client.core.deadline(),
            client.viewport.deadline(),
            client.audio.deadline(),
            client.microphone.deadline(),
            client.view.video.deadline(),
            client.views.video_deadline(),
            client.core.input.deadline(),
            client.ime.deadline(),
            client.pointer_route.deadline(),
            client.stream_input_deadline(),
            client.views.occlusion.deadline(),
            client.passive_focus_deadline(),
            client.diag_flush_at,
            client.pending_topology_notify_at,
            client.stale_owned_deadline(),
            client.caption_menu.as_ref().map(|probe| probe.deadline),
            client
                .released_input
                .as_ref()
                .map(|release| release.deadline),
        ]
        .into_iter()
        .flatten()
        .min();
        if (client.core.remote_allowed()
            && client.core.attachment.is_some()
            && !client.core.switching.busy()
            && (client.view.video.has_decoded_result()
                || (client.view.video.can_submit()
                    && client
                        .view
                        .frames
                        .lock()
                        .expect("frame queue poisoned")
                        .len()
                        > 0)))
            || parked_ready
            || viewer::has_pending_events()
            || !self.events.is_empty()
        {
            return Ok(0);
        }
        let timeout = deadline.map_or(u32::MAX, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u32::MAX - 1)) as u32
        });
        Ok(timeout)
    }
}

/// Whether a catalog `WindowInfo` matches a presented `SurfaceMapping` for
/// window-mode IME lease admission. Initial `Open` strictly requires matching
/// position/window/client geometry, while an already-active lease tolerates a
/// 1-frame `WindowChanged` translation ahead of the matching `VideoFrame`
/// (`ime.placement_in_image` still enforces exact geometry before exposing caret
/// placement).
fn window_ime_surface_matches(
    w: &anyremote_session::WindowInfo,
    surface: &anyremote_session::media::SurfaceMapping,
    same_active_lease: bool,
) -> bool {
    w.window_id == surface.window_id
        && w.foreground
        && w.enabled
        && w.visible
        && !w.minimized
        && w.role != anyremote_session::WindowRole::Menu
        && !w.transient_popup
        && w.geometry.layout_revision == surface.geometry.layout_revision
        && (same_active_lease
            || (w.geometry.position_revision == surface.geometry.position_revision
                && w.geometry.window == surface.geometry.window
                && w.geometry.client == surface.geometry.client))
}

/// Whether a physically held VK sampled on `WM_SETFOCUS` should enter
/// `Keyboard`'s unobserved-held blocker set. Excludes generic modifier aliases
/// (exact left/right `0xA0..=0xA5` are tracked instead), IME protocol/process
/// VKs that never enter `Keyboard::observe`, and local OS shell `Win` keys in
/// mapped-window mode whose `WM_KEYUP` is intentionally swallowed by `viewer`.
fn should_block_focus_held_vk(vk: u16, swallows_local_shell_keys: bool) -> bool {
    if matches!(
        vk,
        0x10..=0x12 | 0x15..=0x1a | 0x1c..=0x1f | 0xe5 | 0xe7 | 0xf0..=0xf5
    ) {
        return false;
    }
    if swallows_local_shell_keys && matches!(vk, 0x5b | 0x5c) {
        return false;
    }
    true
}

#[cfg(test)]
mod focus_blocker_tests {
    use super::*;

    #[test]
    fn focus_held_blocker_filter_excludes_swallowed_win_and_ime_vks_but_keeps_modifiers() {
        // Mapped windows swallow LWin/RWin key-ups locally (e.g. Win+Space IME
        // switch, Win+Tab); blocking them on focus would deadlock raw keys.
        assert!(!should_block_focus_held_vk(0x5b, true));
        assert!(!should_block_focus_held_vk(0x5c, true));
        // Fullscreen remote desktop still forwards Win keys, so Win stays tracked.
        assert!(should_block_focus_held_vk(0x5b, false));
        assert!(should_block_focus_held_vk(0x5c, false));

        // Generic modifier aliases and IME protocol/process VKs never enter Keyboard::observe.
        for excluded in [
            0x10u16, 0x11, 0x12, 0x15, 0x19, 0x1c, 0x1f, 0xe5, 0xe7, 0xf0,
        ] {
            assert!(
                !should_block_focus_held_vk(excluded, true),
                "vk=0x{excluded:02x}"
            );
            assert!(
                !should_block_focus_held_vk(excluded, false),
                "vk=0x{excluded:02x}"
            );
        }

        // Exact left/right modifiers and normal keys remain guarded while held across focus.
        for kept in [
            0x08u16, 0x09, 0x0d, 0x20, 0x41, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5,
        ] {
            assert!(should_block_focus_held_vk(kept, true), "vk=0x{kept:02x}");
        }
    }

    #[test]
    fn active_ime_lease_tolerates_position_lag_while_enforcing_layout_and_initial_open_match() {
        let mut window = crate::test_support::window(true, 1);
        let surface = anyremote_session::media::SurfaceMapping {
            window_id: window.window_id,
            geometry: window.geometry.clone(),
            enabled: true,
            foreground: true,
            capture_timestamp_100ns: 1,
        };
        assert!(window_ime_surface_matches(&window, &surface, false));
        assert!(window_ime_surface_matches(&window, &surface, true));

        // WindowChanged arrives 1 frame ahead of matching VideoFrame after translation:
        // initial Open waits for the frame, while an already-active lease stays open.
        window.geometry.position_revision += 1;
        window.geometry.window[0] += 10;
        window.geometry.client[0] += 10;
        assert!(!window_ime_surface_matches(&window, &surface, false));
        assert!(window_ime_surface_matches(&window, &surface, true));

        // Layout, foreground, or menu changes still retire even an active lease.
        let mut relayout = window.clone();
        relayout.geometry.layout_revision += 1;
        assert!(!window_ime_surface_matches(&relayout, &surface, true));

        let mut unfocused = window.clone();
        unfocused.foreground = false;
        assert!(!window_ime_surface_matches(&unfocused, &surface, true));

        // Transient popup menus (such as tray context menus) never open a TSF
        // text lease so dismissing them cannot stall cleanup with OutcomeUnknown.
        let mut transient = window.clone();
        transient.transient_popup = true;
        assert!(!window_ime_surface_matches(&transient, &surface, false));
        assert!(!window_ime_surface_matches(&transient, &surface, true));
    }
}

#[cfg(test)]
mod retained_drag_e2e_tests {
    use super::*;
    use anyremote_session::{
        Attachment, Button as WireButton, CleanupResult, InputCommand, InputOutcome, InputSnapshot,
        KeyboardState, LeaseState, MappedPointerPoint, RequestId, RetirementReason, ServerEvent,
        ViewTarget, WindowInfo, media::VideoHeader,
    };
    use windows::Win32::{
        Foundation::RECT,
        Graphics::Gdi::{GetWindowRgnBox, NULLREGION},
    };

    fn test_window(window_id: u64, app_id: u64, foreground: bool) -> WindowInfo {
        let mut w = crate::test_support::window(foreground, 1);
        w.window_id = window_id;
        w.app_id = app_id;
        w.app_group_id = Some(format!("app-{app_id}"));
        w.title = format!("window-{window_id}");
        w.mode = Some(anyremote_session::WindowMode::Normal);
        w.geometry.window = [0, 0, 400, 300];
        w.geometry.client = [0, 0, 400, 300];
        w
    }

    fn test_header(attachment: u64, window: &WindowInfo, mapping_id: u64) -> VideoHeader {
        let mut h = crate::test_support::header(mapping_id, 1);
        h.attachment = attachment;
        h.stream_id = attachment;
        h.size = [400, 300];
        if let anyremote_session::media::ViewMapping::Window {
            window_id,
            geometry,
            surfaces,
        } = &mut h.mapping
        {
            *window_id = window.window_id;
            *geometry = window.geometry.clone();
            surfaces[0].window_id = window.window_id;
            surfaces[0].foreground = window.foreground;
            surfaces[0].geometry = window.geometry.clone();
        }
        h
    }

    fn test_embedded_client() -> (Client, mpsc::Receiver<Outgoing>) {
        let viewer = Viewer::new(true, true).expect("idle viewer");
        let device = Device::new(DevicePolicy::Warp).expect("warp device");
        let decoder_options = DecoderOptions {
            backend: DecoderBackend::Software,
            ..DecoderOptions::default()
        };
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let (tx, rx) = mpsc::channel::<Outgoing>(128);
        let frames = Arc::new(Mutex::new(FrameQueue::new()));
        let views = Views::new(device.clone(), decoder_options.clone(), wake.clone(), None);
        let video =
            VideoView::new(device, decoder_options, frames.clone(), wake.clone()).expect("video");
        let audio = crate::playback::Output::new(wake.clone());
        let observer: std::rc::Rc<dyn Fn(EmbeddedEvent)> = std::rc::Rc::new(|_| {});

        let client = Client {
            core: ClientCore::new(None),
            exchange: None,
            ime: crate::ime::Ime::default(),
            view: ViewSlot {
                video,
                viewer,
                frames,
                attachment: None,
                window_id: None,
                last_reported_placement: None,
                restored_hint_maximized: None,
                gesture_carrier: None,
                layout: None,
                parked_presentation: viewport_state::Presentation::Unrestricted,
                picture: Default::default(),
                selection_press: None,
                configured: false,
                background_once: false,
                reopening_background: false,
                related_foreground_once: false,
                related_born_foreground: false,
                related_dragging: false,
                focus_after_drag: false,
                modes: Default::default(),
            },
            views,
            audio,
            microphone: Default::default(),
            wake,
            audio_enabled: false,
            network: tx,
            telemetry: Arc::new(network::NetTelemetry::new()),
            last_user_activity: None,
            last_freeze_dump: None,
            // SAFETY: current thread owns the test viewer HWNDs.
            thread_id: unsafe { GetCurrentThreadId() },
            last_status: String::new(),
            running: true,
            defer_window_focus: true,
            observer: Some(observer),
            shown: None,
            desktop_picture: None,
            reported_attachment: None,
            pointer_route: PointerRoute::Direct,
            released_input: None,
            recent_client_hit: None,
            caption_snap: None,
            caption_menu: None,
            pending_touch_replay: std::collections::VecDeque::new(),
            mapped_input: Default::default(),
            viewport: ViewportState::default(),
            restoration: None,
            drag: Default::default(),
            recovering_picture: false,
            ime_unavailable: false,
            pending_hover: None,
            hover_lane: Default::default(),
            last_sent_hover: None,
            pending_hover_wheel: None,
            hover_wheel_lane: Default::default(),
            pending_focused_move: None,
            focused_move_lane: Default::default(),
            last_sent_focused_move: None,
            pending_focused_wheel: None,
            focused_wheel_lane: Default::default(),
            transient_popup_focused: false,
            last_media_error_log: None,
            suppressed_media_errors: 0,
            diag_cursor: crate::diagnostic_head_seq(),
            diag_wire: None,
            diag_flush_at: None,
            last_key_was_native: false,
            stale_owned_since: None,
            pending_topology_notify_at: None,
            suppress_position_report_until: None,
            directory_dirty: false,
            last_directory: None,
        };
        (client, rx)
    }

    #[test]
    fn production_source_route_capture_carrier_survives_update_desktop_and_focuses_sibling() {
        let (mut client, mut rx) = test_embedded_client();

        let now = Instant::now();
        // Configure exact production host capabilities: mapped_pointer_gestures = false.
        client.core.connected_for_test(1, 1);
        client.core.mapped_pointer_gestures = false;
        client.core.mapped_window_layout = true;

        let win_chrome_main = test_window(155, 100, false);
        let win_unrelated = test_window(182, 200, false);
        let win_chrome_tab = test_window(826, 100, true);
        client.core.windows = vec![
            win_chrome_main.clone(),
            win_unrelated.clone(),
            win_chrome_tab.clone(),
        ];

        let att_main = Attachment {
            id: 2,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 100,
                window_id: 155,
            },
        };
        let att_unrelated = Attachment {
            id: 4,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 200,
                window_id: 182,
            },
        };
        let att_tab = Attachment {
            id: 5,
            connection_id: 1,
            target: ViewTarget::Window {
                app_id: 100,
                window_id: 826,
            },
        };
        client.core.retained.insert(att_main.id, att_main.clone());
        client
            .core
            .retained
            .insert(att_unrelated.id, att_unrelated.clone());
        client.core.retained.insert(att_tab.id, att_tab.clone());
        client.core.attachment = Some(att_tab.clone());
        client.apply_effects().expect("initial reconcile");
        while rx.try_recv().is_ok() {}

        // Seed presented video headers on all three mapped views (main=2, unrelated=4, tab=5).
        let hdr_main = test_header(att_main.id, &win_chrome_main, 11);
        let hdr_unrelated = test_header(att_unrelated.id, &win_unrelated, 12);
        let hdr_tab = test_header(att_tab.id, &win_chrome_tab, 13);
        client
            .views
            .set_test_parked_header(att_main.id, hdr_main.clone());
        client
            .views
            .set_test_parked_header(att_unrelated.id, hdr_unrelated);
        client.view.video.set_test_header(hdr_tab.clone());

        // Establish synchronized input + accepted LMB DOWN + PointerRoute::Source on att=5.
        client.core.input.focus(true);
        client.core.reset_input(0, now).unwrap();
        let reset_wire = client.core.last_wire_for_test();
        let epoch = client.core.input.epoch();
        client.apply_effects().unwrap();
        while rx.try_recv().is_ok() {}
        client
            .core
            .server(
                ServerEvent::InputResult {
                    request_id: RequestId::new(reset_wire).unwrap(),
                    attachment: att_tab.id,
                    sequence: Some(1),
                    outcome: InputOutcome::Accepted,
                    state: Some(InputSnapshot {
                        keyboard: KeyboardState {
                            epoch,
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: Vec::new(),
                    }),
                    cleanup: None,
                },
                now,
            )
            .unwrap();
        let hit_id = RequestId::new(1).unwrap();
        let down_id = client
            .core
            .send_bound_pointer(
                vec![0],
                hdr_tab.mapping_id,
                crate::input_state::Pointer::Button {
                    point: [40, 20],
                    button: anyremote_input::Button::Left,
                    down: true,
                },
                Some(hit_id),
                None,
                now,
            )
            .unwrap()
            .unwrap();
        client.apply_effects().unwrap();
        while rx.try_recv().is_ok() {}
        client
            .core
            .server(
                ServerEvent::InputResult {
                    request_id: down_id,
                    attachment: att_tab.id,
                    sequence: None,
                    outcome: InputOutcome::Accepted,
                    state: Some(InputSnapshot {
                        keyboard: KeyboardState {
                            epoch,
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: vec![WireButton::Left],
                    }),
                    cleanup: None,
                },
                now,
            )
            .unwrap();

        let mut source_drag = viewer::SourceDrag::test_source_for_header(
            hit_id,
            7,
            epoch,
            [100, 100],
            [40, 20],
            &hdr_tab,
        );
        assert!(source_drag.promote(down_id, true, true, vec![2, 4, 5], true));
        client.pointer_route = PointerRoute::Source(Box::new(source_drag));
        client.views.carrier_origin_app_id = Some(100);

        // Origin att=5 closes mid-drag with retained_press -> reconcile_views + update_desktop!
        client
            .core
            .server(
                ServerEvent::AttachmentRetired {
                    attachment: att_tab.id,
                    reason: RetirementReason::SourceClosed,
                    cleanup: CleanupResult::Complete,
                    retained_press: Some(down_id),
                },
                now,
            )
            .unwrap();
        client
            .core
            .server(
                ServerEvent::WindowClosed {
                    window_id: win_chrome_tab.window_id,
                },
                now,
            )
            .unwrap();
        client.apply_effects().expect("enter capture carrier");
        while rx.try_recv().is_ok() {}

        // C1 regression guard: update_desktop must NOT cancel pointer_route or hide the carrier.
        assert_eq!(client.view.gesture_carrier, Some(att_tab.id));
        assert!(client.view.video.header().is_none());
        assert!(matches!(client.pointer_route, PointerRoute::Source(_)));
        let mut rgn_rect = RECT::default();
        // SAFETY: read-only GDI region box query on this test thread's carrier HWND.
        let rgn_kind = unsafe { GetWindowRgnBox(client.view.viewer.hwnd(), &mut rgn_rect) };
        assert_eq!(rgn_kind, NULLREGION);

        // C2 & C3 regression guard: Move + UP over parked att=2 succeed via PointerRoute::Source
        // even with `self.view.video.header() == None` and `mapped_pointer_gestures == false`.
        let landing_main = MappedPointerPoint {
            attachment: att_main.id,
            mapping_id: hdr_main.mapping_id,
            point: [120, 18],
        };
        let move_sample = viewer::SurfacePoint::test_drag_sample(7, [130, 110], Some(landing_main));
        client
            .native_pointer(viewer::Event::Move(move_sample))
            .expect("retained move");
        client.apply_effects().unwrap();
        let mut saw_move = false;
        while let Ok(out) = rx.try_recv() {
            if let Outgoing::Input(req) = out
                && req.attachment == att_tab.id
                && req.observe_root_drag == Some(hit_id)
                && matches!(req.command, InputCommand::PointerMove { .. })
                && req.gesture.and_then(|g| g.over) == Some(landing_main)
            {
                saw_move = true;
            }
        }
        assert!(saw_move, "retained drag PointerMove must reach host");

        let mut up_sample = move_sample;
        up_sample.screen = Some([135, 110]);
        client
            .native_pointer(viewer::Event::Button(
                up_sample,
                anyremote_input::Button::Left,
                false,
            ))
            .expect("retained up");
        client.apply_effects().unwrap();
        let mut up_req_id = None;
        while let Ok(out) = rx.try_recv() {
            if let Outgoing::Input(req) = out
                && req.attachment == att_tab.id
                && matches!(
                    req.command,
                    InputCommand::Button {
                        button: WireButton::Left,
                        down: false,
                        ..
                    }
                )
                && req.gesture.and_then(|g| g.over) == Some(landing_main)
            {
                up_req_id = Some(req.id);
            }
        }
        let up_req_id = up_req_id.expect("retained drag PrimaryUp must reach host");

        // C6 regression guard: InputResult(UP) arrives BEFORE WindowChanged(att=2, fg=true)
        // while LeaseState::Releasing is temporarily active. Must pick att=2 (NOT unrelated
        // higher-ID att=4) and must NOT discard focus_request until LeaseState::Available!
        client
            .core
            .server(
                ServerEvent::Lease {
                    lease: LeaseState::Releasing {
                        attachment: att_tab.id,
                    },
                },
                now,
            )
            .unwrap();
        client
            .core
            .server(
                ServerEvent::InputResult {
                    request_id: up_req_id,
                    attachment: att_tab.id,
                    sequence: None,
                    outcome: InputOutcome::Accepted,
                    state: Some(InputSnapshot {
                        keyboard: KeyboardState {
                            epoch,
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: Vec::new(),
                    }),
                    cleanup: None,
                },
                now,
            )
            .unwrap();
        client.apply_effects().unwrap();
        client.flush_view_requests().unwrap();
        assert!(client.view.gesture_carrier.is_none());
        assert_eq!(
            client.views.focus_request,
            Some(att_main.id),
            "post-drag focus must pick Chrome att=2 (landing/same-app), never unrelated higher-ID att=4, and keep it pending while Releasing"
        );
    }

    #[test]
    fn desktop_suspended_windows_survive_select_and_rebind_same_hwnds_across_desktop_switch() {
        use anyremote_session::{DisplayInfo, ViewInfo};
        use windows::Win32::{
            System::StationsAndDesktops::{
                CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
                SetThreadDesktop,
            },
            UI::WindowsAndMessaging::{IsIconic, SW_SHOWMINNOACTIVE, ShowWindow},
        };
        use windows::core::PCWSTR;

        // Run on a dedicated worker thread attached to an isolated private
        // desktop (never switching the user's active desktop) so we can show
        // real HWNDs and assert `IsWindowVisible` / `IsIconic` across every
        // Desktop Mode transition without flashing on the live desktop.
        let handle = std::thread::spawn(|| {
            let desktop_name: Vec<u16> = format!(
                "AnyRemoteDesktopSuspendTest-{}-{}\0",
                std::process::id(),
                // SAFETY: read-only thread ID query.
                unsafe { GetCurrentThreadId() }
            )
            .encode_utf16()
            .collect();
            // SAFETY: creates and binds an isolated non-interactive desktop
            // exclusively for this worker thread; restored and closed below
            // after `client` and all its HWNDs are dropped.
            let (original, desktop) = unsafe {
                let original = GetThreadDesktop(GetCurrentThreadId()).expect("get thread desktop");
                let desktop = CreateDesktopW(
                    PCWSTR(desktop_name.as_ptr()),
                    PCWSTR::null(),
                    None,
                    DESKTOP_CONTROL_FLAGS(0),
                    0x1000_0000,
                    None,
                )
                .expect("create private desktop");
                SetThreadDesktop(desktop).expect("attach thread to private desktop");
                (original, desktop)
            };

            {
                let (mut client, mut rx) = test_embedded_client();
                let conn = 1;
                client.core.connected_for_test(1, conn);

                let win1 = test_window(155, 100, true);
                let win2 = test_window(182, 200, false);
                let mut win3 = test_window(210, 300, false);
                win3.minimized = true;
                win3.mode = Some(anyremote_session::WindowMode::Minimized);
                let display = DisplayInfo {
                    display_id: 1,
                    name: "DISPLAY1".to_owned(),
                    revision: 1,
                    bounds: [0, 0, 1920, 1080],
                    dpi: 96,
                    primary: true,
                };
                client.core.windows = vec![win1.clone(), win2.clone(), win3.clone()];
                client.core.displays = vec![display.clone()];

                let att1 = Attachment {
                    id: 10,
                    connection_id: conn,
                    target: ViewTarget::Window {
                        app_id: win1.app_id,
                        window_id: win1.window_id,
                    },
                };
                let att2 = Attachment {
                    id: 11,
                    connection_id: conn,
                    target: ViewTarget::Window {
                        app_id: win2.app_id,
                        window_id: win2.window_id,
                    },
                };
                let att3 = Attachment {
                    id: 12,
                    connection_id: conn,
                    target: ViewTarget::Window {
                        app_id: win3.app_id,
                        window_id: win3.window_id,
                    },
                };
                client.core.retained.insert(att1.id, att1.clone());
                client.core.retained.insert(att2.id, att2.clone());
                client.core.retained.insert(att3.id, att3.clone());
                client.core.attachment = Some(att1.clone());
                client.apply_effects().expect("initial reconcile");
                while rx.try_recv().is_ok() {}

                // Show all 3 HWNDs on the private desktop: W1 active visible,
                // W2 parked visible, W3 parked locally minimized (iconic + visible).
                client.view.viewer.show_background();
                client.views.parked[&att2.id].viewer.show_background();
                // SAFETY: test thread owns W3's HWND on this private desktop.
                unsafe {
                    let _ = ShowWindow(
                        client.views.parked[&att3.id].viewer.hwnd(),
                        SW_SHOWMINNOACTIVE,
                    );
                }
                assert_eq!(client.shown, Some(SelectionTarget::Window(win1.window_id)));
                assert!(client.view.viewer.is_visible());
                assert!(client.views.parked[&att2.id].viewer.is_visible());
                assert!(client.views.parked[&att3.id].viewer.is_visible());
                // SAFETY: read-only iconic query on this thread's HWND.
                assert!(unsafe { IsIconic(client.views.parked[&att3.id].viewer.hwnd()).as_bool() });

                let orig_w1 = (client.view.viewer.id(), client.view.viewer.hwnd());
                let orig_w2 = {
                    let slot = client.views.parked.get(&att2.id).expect("parked w2");
                    (slot.viewer.id(), slot.viewer.hwnd())
                };
                let orig_w3 = {
                    let slot = client.views.parked.get(&att3.id).expect("parked w3");
                    (slot.viewer.id(), slot.viewer.hwnd())
                };

                let next_wire =
                    |client: &Client| RequestId::new(client.core.last_wire_for_test()).unwrap();

                // Enter Full Desktop Mode: arm suspend -> close parked views -> Incoming::Select(OpenDisplay).
                client
                    .incoming(Incoming::SetDesktopWindowSuspend { active: true })
                    .unwrap();
                for (req_id, att) in [(1, att2.id), (2, att3.id)] {
                    client
                        .incoming(Incoming::View {
                            id: req_id,
                            connection_id: conn,
                            action: crate::core::ViewAction::Close(att),
                            background_restore: false,
                        })
                        .unwrap();
                    let wire = next_wire(&client);
                    client
                        .incoming(Incoming::Server(Box::new(ServerEvent::Detached {
                            request_id: wire,
                            attachment: att,
                            cleanup: CleanupResult::Complete,
                        })))
                        .unwrap();
                }
                assert!(client.views.desktop_suspended.contains_key(&win2.window_id));
                assert!(client.views.desktop_suspended.contains_key(&win3.window_id));
                assert!(
                    client.views.desktop_suspended[&win2.window_id]
                        .viewer
                        .is_visible()
                );
                assert!(
                    client.views.desktop_suspended[&win3.window_id]
                        .viewer
                        .is_visible()
                );

                // Incoming::Select(OpenDisplay) MUST NOT wipe desktop_suspended,
                // disarm desktop_suspend_windows, OR call SW_HIDE on the active W1.
                client
                    .incoming(Incoming::Select {
                        id: 3,
                        connection_id: conn,
                        intent: EmbeddedIntent::OpenDisplay(display.display_id),
                    })
                    .unwrap();
                assert!(
                    client.views.desktop_suspend_windows,
                    "Incoming::Select must not disarm desktop_suspend_windows"
                );
                assert_eq!(
                    client.views.desktop_suspended.len(),
                    2,
                    "Incoming::Select must not destroy already-suspended parked windows"
                );
                assert!(
                    client.view.viewer.is_visible(),
                    "active window must stay visibly frozen during the 1-RTT Detach -> OpenDisplay window"
                );

                let detach_w1_wire = next_wire(&client);
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Detached {
                        request_id: detach_w1_wire,
                        attachment: att1.id,
                        cleanup: CleanupResult::Complete,
                    })))
                    .unwrap();
                let attach_display_wire = next_wire(&client);
                let att_desktop = Attachment {
                    id: 20,
                    connection_id: conn,
                    target: ViewTarget::Desktop {
                        display_id: display.display_id,
                    },
                };
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Attached {
                        request_id: attach_display_wire,
                        attachment: att_desktop.clone(),
                        view: ViewInfo::Desktop(display.clone()),
                        selected: true,
                    })))
                    .unwrap();
                client
                    .incoming(Incoming::SetDesktopWindowSuspend { active: false })
                    .unwrap();
                while rx.try_recv().is_ok() {}

                // Show the Desktop viewer so we also verify it DOES hide when exiting Desktop Mode.
                client.view.viewer.show_background();
                assert!(client.view.viewer.is_visible());

                // All 3 original ordinary windows must now be visibly frozen in-place in desktop_suspended.
                assert_eq!(client.views.desktop_suspended.len(), 3);
                for (wid, orig) in [
                    (win1.window_id, orig_w1),
                    (win2.window_id, orig_w2),
                    (win3.window_id, orig_w3),
                ] {
                    let slot = client
                        .views
                        .desktop_suspended
                        .get(&wid)
                        .expect("window suspended");
                    assert_eq!((slot.viewer.id(), slot.viewer.hwnd()), orig);
                    assert!(
                        slot.viewer.is_visible(),
                        "suspended window {wid} must remain visible (WS_VISIBLE) while in Desktop Mode"
                    );
                }

                // Exit Desktop Mode directly into primary W1 (Incoming::Select(Open)) + background restore W2, W3.
                client
                    .incoming(Incoming::Select {
                        id: 4,
                        connection_id: conn,
                        intent: EmbeddedIntent::Open(win1.window_id),
                    })
                    .unwrap();
                assert!(
                    !client.view.viewer.is_visible(),
                    "retiring Desktop viewer must still hide immediately on Desktop exit"
                );
                assert_eq!(
                    client.views.desktop_suspended.len(),
                    3,
                    "Incoming::Select(Open) on Desktop exit must preserve desktop_suspended for rebind"
                );
                let detach_desktop_wire = next_wire(&client);
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Detached {
                        request_id: detach_desktop_wire,
                        attachment: att_desktop.id,
                        cleanup: CleanupResult::Complete,
                    })))
                    .unwrap();
                let attach_w1_wire = next_wire(&client);
                let att1_new = Attachment {
                    id: 30,
                    connection_id: conn,
                    target: att1.target,
                };
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Attached {
                        request_id: attach_w1_wire,
                        attachment: att1_new.clone(),
                        view: ViewInfo::Window(win1.clone()),
                        selected: true,
                    })))
                    .unwrap();
                assert_eq!(
                    (client.view.viewer.id(), client.view.viewer.hwnd()),
                    orig_w1,
                    "primary window must rebind its exact original HWND"
                );
                assert!(
                    client.view.viewer.is_visible(),
                    "rebound primary window must still be visible without SW_HIDE/SW_SHOW churn"
                );
                assert_eq!(client.views.desktop_suspended.len(), 2);

                let mut rebound_parked = Vec::new();
                for (req_id, new_att_id, win, orig) in
                    [(5, 31, &win2, orig_w2), (6, 32, &win3, orig_w3)]
                {
                    client
                        .incoming(Incoming::View {
                            id: req_id,
                            connection_id: conn,
                            action: crate::core::ViewAction::OpenWindow(win.window_id),
                            background_restore: true,
                        })
                        .unwrap();
                    let wire = next_wire(&client);
                    let att_new = Attachment {
                        id: new_att_id,
                        connection_id: conn,
                        target: ViewTarget::Window {
                            app_id: win.app_id,
                            window_id: win.window_id,
                        },
                    };
                    client
                        .incoming(Incoming::Server(Box::new(ServerEvent::Attached {
                            request_id: wire,
                            attachment: att_new.clone(),
                            view: ViewInfo::Window(win.clone()),
                            selected: false,
                        })))
                        .unwrap();
                    let slot = client
                        .views
                        .parked
                        .get(&new_att_id)
                        .expect("rebound parked");
                    assert_eq!(
                        (slot.viewer.id(), slot.viewer.hwnd()),
                        orig,
                        "parked window must rebind its exact original HWND"
                    );
                    assert!(slot.viewer.is_visible());
                    rebound_parked.push(new_att_id);
                }
                // SAFETY: read-only iconic query on W3's rebound HWND.
                let w3_iconic =
                    unsafe { IsIconic(client.views.parked[&32].viewer.hwnd()).as_bool() };
                assert!(
                    w3_iconic,
                    "locally minimized window must stay iconic across Desktop round-trip"
                );
                client.incoming(Incoming::SweepDesktopSuspended).unwrap();
                assert!(client.views.desktop_suspended.is_empty());
                assert_eq!(rebound_parked.len(), 2);

                // Verify CloseDisplay preserves desktop_suspended, whereas ReturnLocal clears it.
                client
                    .incoming(Incoming::SetDesktopWindowSuspend { active: true })
                    .unwrap();
                client
                    .incoming(Incoming::Select {
                        id: 7,
                        connection_id: conn,
                        intent: EmbeddedIntent::OpenDisplay(display.display_id),
                    })
                    .unwrap();
                assert!(client.view.viewer.is_visible());
                let detach_w1_again = next_wire(&client);
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Detached {
                        request_id: detach_w1_again,
                        attachment: att1_new.id,
                        cleanup: CleanupResult::Complete,
                    })))
                    .unwrap();
                let attach_display_again = next_wire(&client);
                let att_desktop_2 = Attachment {
                    id: 40,
                    connection_id: conn,
                    target: att_desktop.target,
                };
                client
                    .incoming(Incoming::Server(Box::new(ServerEvent::Attached {
                        request_id: attach_display_again,
                        attachment: att_desktop_2,
                        view: ViewInfo::Desktop(display.clone()),
                        selected: true,
                    })))
                    .unwrap();
                assert!(client.views.desktop_suspended.contains_key(&win1.window_id));

                client
                    .incoming(Incoming::Select {
                        id: 8,
                        connection_id: conn,
                        intent: EmbeddedIntent::CloseDisplay(display.display_id),
                    })
                    .unwrap();
                assert!(
                    client.views.desktop_suspended.contains_key(&win1.window_id),
                    "Incoming::Select(CloseDisplay) must keep desktop_suspended intact for post-close rebind"
                );

                client
                    .incoming(Incoming::DesktopAction {
                        id: 9,
                        connection_id: conn,
                        action: crate::DesktopAction::ReturnLocal(1),
                    })
                    .unwrap();
                assert!(!client.views.desktop_suspend_windows);
                assert!(client.views.desktop_suspended.is_empty());
            }

            // SAFETY: all HWNDs created on `desktop` were destroyed when `client`
            // dropped above; restore original desktop and close the private one.
            unsafe {
                let _ = SetThreadDesktop(original);
                let _ = CloseDesktop(desktop);
            }
        });
        handle
            .join()
            .expect("private-desktop desktop-suspend visibility test thread");
    }
}
