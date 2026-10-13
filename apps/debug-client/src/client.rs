use crate::{
    attachment_switch::{AttachmentSwitch, Plan, Selection, Step},
    commands::{self, Command, Request},
    frame_queue::FrameQueue,
    input_gate::in_client,
    mapping::image_point,
    network::{self, Events, Incoming, Outgoing},
    presenter::Presenter,
    viewer::{self, Viewer},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_input::{Keyboard, KeyboardEvent, RawKey};
use anyremote_session::{
    Attachment, Command as Control, ControlRequest, InputCommand, InputRequest, ServerEvent,
    media::VideoHeader,
};
use anyremote_windows_capture::{Capture, Options as CaptureOptions, Target};
use anyremote_windows_graphics::{Device, DevicePolicy, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, Decoder, DecoderBackend, DecoderOptions, EncodedFrame, FrameTiming,
    StreamDescription, Wait,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use windows::Win32::{
    Foundation::WAIT_FAILED,
    System::{
        Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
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
    let (mut stdio, mut attach) = (false, None);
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

struct Pending {
    ids: Vec<u64>,
    keyboard: bool,
    epoch: u64,
    started: Instant,
}
struct Sample {
    id: u64,
    points: Vec<[u32; 2]>,
    header: VideoHeader,
    capture: Capture,
    deadline: Instant,
}

struct DeferredPointer {
    attachment: u64,
    layout_revision: u64,
    size: [u32; 2],
    point: [i32; 2],
    button: Option<anyremote_input::Button>,
    down: bool,
}

struct Client {
    device: Arc<Device>,
    decoder: Decoder,
    decoder_options: DecoderOptions,
    cancellation: Cancellation,
    presenter: Option<Presenter>,
    image: Option<Image>,
    header: Option<VideoHeader>,
    sample: Option<Sample>,
    network: mpsc::Sender<Outgoing>,
    frames: Arc<Mutex<FrameQueue>>,
    thread_id: u32,
    connected: bool,
    session_id: Option<u64>,
    attachment: Option<Attachment>,
    switching: AttachmentSwitch,
    remembered_window: Option<u64>,
    wire_id: u64,
    pending: HashMap<u64, Pending>,
    keyboard: Keyboard,
    keys: VecDeque<(KeyboardEvent, u64)>,
    epoch: u64,
    focused: bool,
    buttons: Vec<anyremote_input::Button>,
    local_buttons: Vec<anyremote_input::Button>,
    activation: Option<u64>,
    arming: bool,
    activation_mapping: u64,
    activation_deadline: Option<Instant>,
    click_bootstrap: bool,
    click_fallback: bool,
    deferred: VecDeque<DeferredPointer>,
    windows: Vec<anyremote_session::WindowInfo>,
    last_status: String,
    recovery_requested: Option<u64>,
    rendered: u64,
    running: bool,
    // Drop the native window after capture, decoder and swapchain owners.
    viewer: Viewer,
}

impl Client {
    fn send(&mut self, outgoing: Outgoing) -> Result<()> {
        if let Err(error) = self.network.try_send(outgoing) {
            // Closing the sender terminates the connection worker even when its queue is full.
            // Queued UP/reset events are never silently dropped while forwarding continues.
            self.running = false;
            bail!("network command queue unavailable; connection will close: {error}");
        }
        Ok(())
    }

    fn next_id(&mut self, ids: Vec<u64>, keyboard: bool) -> Result<u64> {
        ensure!(self.connected, "not connected");
        if self.pending.len() >= 256 {
            self.running = false;
            bail!("request queue overflow; connection will close for input cleanup");
        }
        self.wire_id = self
            .wire_id
            .checked_add(1)
            .context("wire request ID exhausted")?;
        self.pending.insert(
            self.wire_id,
            Pending {
                ids,
                keyboard,
                epoch: self.epoch,
                started: Instant::now(),
            },
        );
        Ok(self.wire_id)
    }

    fn control(&mut self, id: u64, command: Control) -> Result<()> {
        let wire = self.next_id(vec![id], false)?;
        emit(json!({"event":"send_control","id":id,"wire_id":wire,"command":command}))?;
        self.send(Outgoing::Control(ControlRequest { id: wire, command }))
    }

    fn input(&mut self, ids: Vec<u64>, command: InputCommand, keyboard: bool) -> Result<()> {
        let attachment = self.attached()?;
        let wire = self.next_id(ids, keyboard)?;
        emit(
            json!({"event":"send_input","wire_id":wire,"attachment":attachment,"command":command}),
        )?;
        self.send(Outgoing::Input(InputRequest {
            id: wire,
            attachment,
            command,
        }))
    }

    fn attached(&self) -> Result<u64> {
        ensure!(!self.switching.busy(), "window switch is in progress");
        self.attachment
            .as_ref()
            .map(|a| a.id)
            .context("no active attachment")
    }

    fn error(id: u64, code: &str, error: impl std::fmt::Display) -> Result<()> {
        emit(json!({"event":"error","id":id,"code":code,"message":error.to_string()}))
    }

    fn select_window(&mut self, id: u64, window: Option<u64>) -> Result<()> {
        ensure!(self.connected, "not connected");
        ensure!(window != Some(0), "window id must be nonzero");
        if let Some(previous) = self.switching.select(Selection { id, window }) {
            Self::error(
                previous.id,
                "superseded",
                "a newer window selection replaced this request",
            )?;
        }
        emit(json!({"event":"selection","id":id,"window_id":window,"attachment":self.attachment}))?;
        self.drive_switch(None)
    }

    fn cancel_selection(&mut self, code: &str, reason: &str) -> Result<()> {
        if let Some(selection) = self.switching.cancel() {
            Self::error(selection.id, code, reason)?;
        }
        Ok(())
    }

    fn clear_display(&mut self, clear_queue: bool) -> Result<()> {
        self.header = None;
        self.image = None;
        if let Some(sample) = self.sample.take() {
            Self::error(
                sample.id,
                "attachment_changed",
                "pixel sample cancelled by window transition",
            )?;
        }
        self.presenter = None;
        self.viewer.clear_surface();
        if clear_queue {
            self.frames.lock().expect("frame queue poisoned").clear();
        }
        self.decoder = Decoder::new(self.device.clone(), self.decoder_options.clone())?;
        self.recovery_requested = None;
        Ok(())
    }

    fn drive_switch(&mut self, completion: Option<&ServerEvent>) -> Result<()> {
        let current = self.attachment.as_ref().map(|a| (a.id, a.window_id));
        let Some(plan) = self.switching.plan(current) else {
            return Ok(());
        };
        match plan {
            Plan::Send(step) => {
                self.invalidate_input()?;
                self.remembered_window = None;
                self.clear_display(true)?;
                let command = match step {
                    Step::Detach(attachment) => Control::Detach { attachment },
                    Step::Attach(window_id) => Control::Attach { window_id },
                };
                self.control(0, command)?;
                self.switching.sent(self.wire_id, step);
            }
            Plan::Complete(selection) => {
                self.remembered_window = selection.window;
                if let Some(window) = selection.window {
                    self.viewer.select_window(window);
                }
                let event = match completion {
                    Some(event) => Some(event.clone()),
                    None => self.attachment.as_ref().and_then(|attachment| {
                        self.windows
                            .iter()
                            .find(|w| w.window_id == attachment.window_id)
                            .map(|window| ServerEvent::Attached {
                                request_id: 0,
                                attachment: attachment.clone(),
                                window: window.clone(),
                            })
                    }),
                };
                if selection.id != 0
                    && let Some(event) = event
                {
                    emit(
                        json!({"event":"reply","id":selection.id,"wire_id":request_id(&event),"message":event,"unchanged":completion.is_none()}),
                    )?;
                } else {
                    emit(
                        json!({"event":"selection_complete","id":selection.id,"window_id":selection.window,"attachment":self.attachment,"unchanged":completion.is_none()}),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn invalidate_input(&mut self) -> Result<KeyboardEvent> {
        self.activation = None;
        self.arming = false;
        self.activation_deadline = None;
        self.click_bootstrap = false;
        self.click_fallback = false;
        self.deferred.clear();
        self.local_buttons.clear();
        for (_, id) in self.keys.drain(..) {
            if id != 0 {
                Self::error(id, "input_reset", "queued input invalidated by reset")?;
            }
        }
        self.buttons.clear();
        let reset = self.keyboard.reset()?;
        let KeyboardEvent::KeyboardReset { epoch } = reset else {
            unreachable!()
        };
        self.epoch = epoch;
        Ok(reset)
    }

    fn reset_input(&mut self, id: u64) -> Result<()> {
        let reset = self.invalidate_input()?;
        self.keys.push_back((reset, id));
        self.flush_keys()
    }

    fn activate(&mut self, id: u64) -> Result<()> {
        let attachment = self.attached()?;
        self.invalidate_input()?;
        self.control(id, Control::Activate { attachment })?;
        self.activation = Some(self.wire_id);
        self.arming = true;
        self.activation_mapping = self.header.as_ref().map_or(0, |h| h.mapping_id);
        self.activation_deadline = Some(Instant::now() + Duration::from_secs(5));
        Ok(())
    }

    fn refresh_status(&mut self) {
        let input = if !self.connected {
            "Disconnected - Connect to retry"
        } else if self.switching.busy() {
            "Switching window - waiting for attachment cleanup / acknowledgment"
        } else if self.attachment.is_none() {
            "Select a remote window and Attach"
        } else if self.arming {
            "Input waiting for remote activation / reset acknowledgment"
        } else if !self.focused {
            "Input paused - click the video to control the remote window"
        } else if !self.keyboard.is_synchronized() {
            "Input paused - click the remote client area to retry activation"
        } else if !self.remote_foreground() {
            "Input paused - remote window is not foreground; click to activate"
        } else {
            "Input ready - remote client area accepts mouse and keyboard"
        };
        let status = format!(
            "{input} | window {} | switching to {:?} | attachment {} | epoch {} | frame {} | pending {}",
            self.attachment.as_ref().map_or(0, |a| a.window_id),
            self.switching.desired().and_then(|s| s.window),
            self.attachment.as_ref().map_or(0, |a| a.id),
            self.epoch,
            self.rendered,
            self.pending.len()
        );
        if status != self.last_status {
            self.viewer.set_status(&status);
            self.last_status = status;
        }
    }

    fn remote_foreground(&self) -> bool {
        self.windows.iter().any(|w| {
            w.foreground && Some(w.window_id) == self.attachment.as_ref().map(|a| a.window_id)
        })
    }

    fn begin_click(
        &mut self,
        id: u64,
        point: [i32; 2],
        button: anyremote_input::Button,
    ) -> Result<()> {
        let header = self.header.clone().context("no displayed frame mapping")?;
        ensure!(
            in_client(point, header.size, &header.geometry),
            "click outside remote client area"
        );
        let deferred = std::mem::take(&mut self.deferred);
        let reset = self.invalidate_input()?;
        let batch = self.keyboard.prepare(&[reset])?;
        let sequence = batch.sequence();
        self.deferred = deferred;
        self.input(
            vec![id],
            InputCommand::BeginClick {
                sequence,
                epoch: self.epoch,
                mapping_id: header.mapping_id,
                point,
                button: button.into(),
            },
            true,
        )?;
        self.local_buttons.push(button);
        self.click_bootstrap = true;
        self.arming = true;
        self.activation_mapping = header.mapping_id;
        self.activation_deadline = Some(Instant::now() + Duration::from_secs(5));
        self.control(
            0,
            Control::RequestKeyframe {
                attachment: self.attached()?,
            },
        )?;
        Ok(())
    }

    fn update_windows(&self) {
        self.viewer.set_windows(
            self.windows
                .iter()
                .map(|w| (w.window_id, w.title.clone()))
                .collect(),
        );
    }

    fn flush_keys(&mut self) -> Result<()> {
        if self.keys.is_empty() || self.attachment.is_none() {
            return Ok(());
        }
        let count = if matches!(
            self.keys.front(),
            Some((KeyboardEvent::KeyboardReset { .. }, _))
        ) {
            1
        } else {
            self.keys.len().min(256)
        };
        let events: Vec<_> = self
            .keys
            .iter()
            .take(count)
            .map(|(event, _)| event.clone())
            .collect();
        let batch = match self.keyboard.prepare(&events) {
            Ok(batch) => batch,
            Err(anyremote_input::Error::InFlight) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let ids = self.keys.drain(..count).map(|(_, id)| id).collect();
        self.input(
            ids,
            InputCommand::Keyboard {
                sequence: batch.sequence(),
                events: batch.events().iter().cloned().map(Into::into).collect(),
            },
            true,
        )
    }

    fn key(&mut self, id: u64, raw: RawKey, forwarding: bool) -> Result<()> {
        if self.keys.len() >= 256 {
            self.reset_input(0)?;
            bail!("keyboard queue overflow; reset required before further input");
        }
        if let Some(event) = self.keyboard.observe(
            raw,
            forwarding && self.connected && self.attachment.is_some() && !self.switching.busy(),
        )? {
            self.keys.push_back((event, id));
            self.flush_keys()?;
        } else if id != 0 {
            emit(
                json!({"event":"input_ignored","id":id,"synchronized":self.keyboard.is_synchronized(),"epoch":self.epoch}),
            )?;
        }
        Ok(())
    }

    fn pointer_context(&self, point: [i32; 2]) -> Result<(u64, u64)> {
        self.attached()?;
        ensure!(
            self.keyboard.is_synchronized(),
            "input reset has not been acknowledged"
        );
        let header = self.header.as_ref().context("no displayed frame mapping")?;
        ensure!(
            Some(header.attachment) == self.attachment.as_ref().map(|a| a.id),
            "stale displayed attachment"
        );
        ensure!(
            (0..2).all(|i| point[i] >= 0 && (point[i] as u32) < header.size[i]),
            "point outside displayed image"
        );
        Ok((self.epoch, header.mapping_id))
    }

    fn command(&mut self, request: Request) -> Result<()> {
        let id = request.id;
        ensure!(
            !self.pending.values().any(|p| p.ids.contains(&id))
                && !self.keys.iter().any(|(_, old)| *old == id)
                && self
                    .switching
                    .desired()
                    .is_none_or(|selection| selection.id != id)
                && self.sample.as_ref().is_none_or(|s| s.id != id),
            "duplicate pending request id"
        );
        match request.command {
            Command::List => self.control(id, Control::ListWindows)?,
            Command::Attach { window_id } => {
                self.select_window(id, Some(window_id))?;
            }
            Command::Detach => {
                self.remembered_window = None;
                self.select_window(id, None)?;
            }
            Command::Focus => self.activate(id)?,
            Command::BeginClick { point, button } => self.begin_click(id, point, button.into())?,
            Command::Resize { size } => {
                ensure!(
                    size.into_iter().all(|n| n > 0 && n <= 16384),
                    "invalid remote client size"
                );
                self.control(
                    id,
                    Control::Resize {
                        attachment: self.attached()?,
                        size,
                    },
                )?;
            }
            Command::Keyframe => self.control(
                id,
                Control::RequestKeyframe {
                    attachment: self.attached()?,
                },
            )?,
            Command::State => {
                let queue = self.frames.lock().expect("frame queue poisoned");
                emit(
                    json!({"event":"state","id":id,"connected":self.connected,"attachment":self.attachment,"switching":self.switching.busy(),"switching_to":self.switching.desired().and_then(|s|s.window),"epoch":self.epoch,"synchronized":self.keyboard.is_synchronized(),"frame":self.header,"queued":queue.len(),"dropped":queue.dropped(),"pending":self.pending.len(),"focused":self.focused}),
                )?;
                drop(queue);
                if self.connected {
                    self.control(id, Control::Status)?;
                }
            }
            Command::Inputreset => {
                self.attached()?;
                self.reset_input(id)?;
            }
            Command::Disconnect => {
                self.cancel_selection("disconnected", "window selection cancelled by disconnect")?;
                self.invalidate_input()?;
                self.send(Outgoing::Disconnect(id))?;
            }
            Command::Reconnect => {
                ensure!(!self.connected, "disconnect before reconnect");
                self.send(Outgoing::Connect(id))?;
            }
            Command::Quit => {
                emit(json!({"event":"quit","id":id}))?;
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
            Command::Pointer { point } => {
                let (epoch, mapping_id) = self.pointer_context(point)?;
                self.input(
                    vec![id],
                    InputCommand::PointerMove {
                        epoch,
                        mapping_id,
                        point,
                    },
                    false,
                )?;
            }
            Command::Button {
                point,
                button,
                down,
            } => {
                let (epoch, mapping_id) = self.pointer_context(point)?;
                self.input(
                    vec![id],
                    InputCommand::Button {
                        epoch,
                        mapping_id,
                        point,
                        button: anyremote_input::Button::from(button).into(),
                        down,
                    },
                    false,
                )?;
            }
            Command::Wheel {
                point,
                delta,
                horizontal,
            } => {
                let (epoch, mapping_id) = self.pointer_context(point)?;
                self.input(
                    vec![id],
                    InputCommand::Wheel {
                        epoch,
                        mapping_id,
                        point,
                        delta,
                        horizontal,
                    },
                    false,
                )?;
            }
            Command::View { size } => {
                self.viewer.resize(size)?;
                emit(json!({"event":"view","id":id,"size":self.viewer.size()?}))?;
            }
            Command::Sample { points } => self.sample_decoded(id, &points)?,
            Command::SamplePresented { points } => self.start_sample(id, points)?,
        }
        Ok(())
    }

    fn clear_attachment(&mut self) -> Result<()> {
        self.invalidate_input()?;
        self.attachment = None;
        self.clear_display(true)
    }

    fn server(&mut self, event: ServerEvent) -> Result<()> {
        let wire = request_id(&event);
        let pending = wire.and_then(|id| self.pending.remove(&id));
        if let ServerEvent::WindowClosed { window_id } = &event {
            self.windows.retain(|w| w.window_id != *window_id);
            self.update_windows();
            if self
                .switching
                .desired()
                .is_some_and(|s| s.window == Some(*window_id))
            {
                self.cancel_selection(
                    "window_closed",
                    "selected window closed during the transition",
                )?;
            }
        }
        if matches!(event, ServerEvent::Error { .. })
            && wire.is_some_and(|wire| self.switching.failed(wire))
        {
            if let Some(selection) = self.switching.cancel() {
                emit(json!({"event":"reply","id":selection.id,"wire_id":wire,"message":event}))?;
            }
            // A failed detach may leave the old attachment live. Restore only
            // its display; input remains invalidated until an explicit reset.
            if let Some(attachment) = &self.attachment {
                self.viewer.select_window(attachment.window_id);
                self.control(
                    0,
                    Control::RequestKeyframe {
                        attachment: attachment.id,
                    },
                )?;
            }
        }
        match &event {
            ServerEvent::Welcome { session_id, .. } => {
                if self
                    .session_id
                    .is_some_and(|previous| previous != *session_id)
                {
                    self.remembered_window = None;
                    emit(
                        json!({"event":"session_changed","previous":self.session_id,"current":session_id,"reattach_required":true}),
                    )?;
                }
                self.session_id = Some(*session_id);
                self.control(0, Control::ListWindows)?;
                if self.attachment.is_none()
                    && let Some(window_id) = self.remembered_window
                {
                    self.select_window(0, Some(window_id))?;
                }
            }
            ServerEvent::Attached {
                attachment,
                window,
                request_id,
            } => {
                if !self
                    .switching
                    .confirmed(*request_id, Step::Attach(attachment.window_id))
                {
                    Self::error(
                        0,
                        "unexpected_attachment",
                        "unmatched attachment reply; closing connection",
                    )?;
                    self.send(Outgoing::Disconnect(0))?;
                    return Ok(());
                }
                // Control and video use independent QUIC streams. Preserve an initial
                // IDR that reached the bounded media queue before this attach reply.
                self.invalidate_input()?;
                self.clear_display(false)?;
                self.attachment = Some(attachment.clone());
                if let Some(previous) = self
                    .windows
                    .iter_mut()
                    .find(|w| w.window_id == window.window_id)
                {
                    *previous = window.clone();
                } else {
                    self.windows.push(window.clone());
                }
                self.update_windows();
                self.viewer.select_window(attachment.window_id);
                self.drive_switch(Some(&event))?;
            }
            ServerEvent::Windows { windows, .. } => {
                self.windows.clone_from(windows);
                self.update_windows();
            }
            ServerEvent::WindowChanged { window } => {
                if let Some(previous) = self
                    .windows
                    .iter_mut()
                    .find(|w| w.window_id == window.window_id)
                {
                    *previous = window.clone();
                    self.update_windows();
                }
            }
            ServerEvent::Detached {
                attachment,
                request_id,
            } => {
                let confirmed = self
                    .switching
                    .confirmed(*request_id, Step::Detach(*attachment));
                if Some(*attachment) == self.attachment.as_ref().map(|a| a.id) {
                    self.clear_attachment()?;
                    if !confirmed {
                        // id=0 means logical retirement, including failed cleanup.
                        // It cannot authorize a replacement Attach.
                        self.remembered_window = None;
                        self.cancel_selection(
                            "attachment_retired",
                            "attachment retired without matching cleanup confirmation",
                        )?;
                    }
                }
                if confirmed {
                    self.drive_switch(Some(&event))?;
                }
            }
            ServerEvent::Active {
                attachment,
                request_id,
            } if Some(*attachment) == self.attachment.as_ref().map(|a| a.id)
                && self.activation == Some(*request_id) =>
            {
                // Preserve only the gesture that initiated this activation. A stale
                // Active after focus loss must never reopen the forwarding barrier.
                let deferred = std::mem::take(&mut self.deferred);
                let deadline = self.activation_deadline;
                self.reset_input(0)?;
                self.deferred = deferred;
                self.arming = true;
                self.activation_deadline = deadline;
                self.control(
                    0,
                    Control::RequestKeyframe {
                        attachment: *attachment,
                    },
                )?;
            }
            ServerEvent::InputAck {
                attachment,
                sequence,
                state,
                buttons,
                ..
            } if Some(*attachment) == self.attachment.as_ref().map(|a| a.id)
                && !self.switching.busy() =>
            {
                // A delayed old ACK must not release the new epoch's barrier or
                // overwrite its button ownership. Pointer/release ACKs can also
                // invalidate the keyboard even though they have no sequence.
                if state.epoch == self.epoch && !state.synchronized {
                    self.invalidate_input()?;
                }
                if let Some(sequence) = sequence
                    && let Err(error) = self.keyboard.acknowledge(*sequence, &state.clone().into())
                {
                    Self::error(0, "keyboard_ack", error)?;
                    self.reset_input(0)?;
                }
                if state.epoch == self.epoch {
                    self.buttons = buttons.iter().copied().map(Into::into).collect();
                }
                self.flush_keys()?;
            }
            ServerEvent::WindowClosed { window_id }
                if Some(*window_id) == self.attachment.as_ref().map(|a| a.window_id) =>
            {
                self.remembered_window = None;
                self.cancel_selection(
                    "window_closed",
                    "current source closed during window transition",
                )?;
                self.clear_attachment()?;
            }
            ServerEvent::Error {
                code: anyremote_session::ErrorCode::NotForeground,
                ..
            } if wire.is_some_and(|id| self.activation == Some(id))
                && self.focused
                && self.deferred.front().is_some_and(|p| p.down) =>
            {
                // Denial can itself change the input revision. Keep the original
                // gesture until a fresh picture includes the host's denial barrier.
                self.activation = None;
                self.click_fallback = true;
                self.activation_mapping = self.header.as_ref().map_or(0, |h| h.mapping_id);
                self.control(
                    0,
                    Control::RequestKeyframe {
                        attachment: self.attached()?,
                    },
                )?;
            }
            ServerEvent::Error { .. }
                if pending
                    .as_ref()
                    .is_some_and(|p| p.keyboard && p.epoch == self.epoch)
                    || wire.is_some_and(|id| self.activation == Some(id)) =>
            {
                self.invalidate_input()?;
                // A request may fail before reaching the native receiver (for
                // example, a retired mapping). Confirm cleanup explicitly.
                if self.attachment.is_some() {
                    self.input(vec![0], InputCommand::Release, false)?;
                }
            }
            _ => {}
        }
        if let Some(pending) = pending {
            for id in pending.ids {
                if id != 0 {
                    emit(json!({"event":"reply","id":id,"wire_id":wire,"message":event}))?;
                } else {
                    emit(json!({"event":"server","message":event}))?;
                }
            }
        } else {
            emit(json!({"event":"server","message":event}))?;
        }
        Ok(())
    }

    fn incoming(&mut self, incoming: Incoming) -> Result<()> {
        match incoming {
            Incoming::Command(request) => {
                let id = request.id;
                if let Err(error) = self.command(request) {
                    Self::error(id, "command", format!("{error:#}"))?;
                }
            }
            Incoming::CommandError(error) => Self::error(0, "invalid_json", error)?,
            Incoming::Connected { id, peer } => {
                self.connected = true;
                emit(json!({"event":"connected","id":id,"peer":peer}))?;
            }
            Incoming::Disconnected { id, reason } => {
                self.connected = false;
                if self.switching.busy() {
                    self.remembered_window = None;
                }
                if let Some(selection) = self.switching.disconnected() {
                    Self::error(selection.id, "disconnected", &reason)?;
                }
                for pending in self.pending.drain().map(|(_, p)| p) {
                    for id in pending.ids {
                        if id != 0 {
                            Self::error(id, "disconnected", &reason)?;
                        }
                    }
                }
                self.clear_attachment()?;
                emit(json!({"event":"disconnected","id":id,"reason":reason}))?;
            }
            Incoming::Server(event) => self.server(event)?,
            Incoming::MediaError(error) => {
                Self::error(0, "media", error)?;
                // The network reader already invalidated this prediction chain.
                // A newer IDR may have arrived before this diagnostic was drained.
            }
            Incoming::EndOfInput => self.running = false,
        }
        Ok(())
    }

    fn recover(&mut self) -> Result<()> {
        self.frames.lock().expect("frame queue poisoned").recover();
        let revision = self
            .frames
            .lock()
            .expect("frame queue poisoned")
            .recovery_revision();
        self.request_recovery(revision)
    }

    fn request_recovery(&mut self, revision: u64) -> Result<()> {
        if !self.switching.busy()
            && self.recovery_requested != Some(revision)
            && let Some(attachment) = self.attachment.as_ref().map(|a| a.id)
        {
            self.recovery_requested = Some(revision);
            self.control(0, Control::RequestKeyframe { attachment })?;
        }
        Ok(())
    }

    fn frame(&mut self) -> Result<()> {
        // Keep the displayed image stable until its compositor sample is captured.
        // Also retain initial media until the independently delivered attach reply.
        if self.sample.is_some() || self.attachment.is_none() || self.switching.busy() {
            return Ok(());
        }
        let notice = self.frames.lock().expect("frame queue poisoned").notice();
        if let Some((dropped, waiting, revision)) = notice {
            emit(
                json!({"event":"queue","dropped":dropped,"waiting_keyframe":waiting,"capacity":3}),
            )?;
            if waiting {
                self.request_recovery(revision)?;
            }
        }
        let queued = self.frames.lock().expect("frame queue poisoned").pop();
        let Some(queued) = queued else {
            return Ok(());
        };
        let frame = queued.frame;
        if Some(frame.header.attachment) != self.attachment.as_ref().map(|a| a.id) {
            return Ok(());
        }
        let header = frame.header;
        let h264_bytes = frame.h264.len();
        let alpha_bytes = frame.alpha.as_ref().map_or(0, Vec::len);
        let packet = EncodedFrame::from_parts(
            StreamDescription {
                stream_id: header.stream_id,
                generation: header.generation,
                size: header.size,
            },
            header.sequence,
            FrameTiming {
                timestamp_100ns: header.timestamp_100ns,
                duration_100ns: header.duration_100ns,
            },
            header.frame_rate,
            frame.h264,
            frame.alpha.map_or(AlphaPlane::Opaque, AlphaPlane::Full),
        )?;
        if queued.reset_decoder {
            self.decoder.reset();
        }
        let start = Instant::now();
        let decoded = match self.decoder.decode(
            &packet,
            Wait {
                deadline: Instant::now() + Duration::from_secs(2),
                cancellation: &self.cancellation,
            },
        ) {
            Ok(decoded) => decoded,
            Err(error) => {
                Self::error(0, "decode", error)?;
                self.recover()?;
                return Ok(());
            }
        };
        let decode_us = start.elapsed().as_micros();
        let present_start = Instant::now();
        if self.presenter.is_none() {
            self.presenter = Some(Presenter::new(
                self.device.clone(),
                self.viewer.surface_hwnd(),
                header.size,
            )?);
        }
        self.presenter
            .as_mut()
            .expect("presenter initialized")
            .present(decoded.image())?;
        self.viewer.surface_presented();
        self.image = Some(decoded.image().clone());
        self.header = Some(header.clone());
        self.rendered += 1;
        if header.keyframe {
            self.recovery_requested = None;
        }
        if self.rendered == 1 || header.keyframe || self.rendered.is_multiple_of(60) {
            let queue = self.frames.lock().expect("frame queue poisoned");
            emit(
                json!({"event":"frame","attachment":header.attachment,"generation":header.generation,"sequence":header.sequence,"mapping_id":header.mapping_id,"size":header.size,"timing":{"timestamp_100ns":header.timestamp_100ns,"capture_timestamp_100ns":header.capture_timestamp_100ns,"duration_100ns":header.duration_100ns},"presented":true,"decode_us":decode_us,"present_us":present_start.elapsed().as_micros(),"h264_bytes":h264_bytes,"alpha_bytes":alpha_bytes,"queued":queue.len(),"dropped":queue.dropped()}),
            )?;
        }
        Ok(())
    }

    fn sample_decoded(&self, id: u64, points: &[[u32; 2]]) -> Result<()> {
        let image = self.image.as_ref().context("no decoded image")?;
        let pixels = image.readback()?;
        let samples = sample_pixels(&pixels, image.size(), points)?;
        emit(
            json!({"event":"sample","id":id,"source":"decoded","header":self.header,"size":image.size(),"points":samples}),
        )
    }

    fn start_sample(&mut self, id: u64, points: Vec<[u32; 2]>) -> Result<()> {
        ensure!(
            self.sample.is_none(),
            "a presented sample is already pending"
        );
        let header = self.header.clone().context("no displayed image")?;
        ensure!(
            !points.is_empty() && points.len() <= 64,
            "sample requires 1..=64 points"
        );
        ensure!(
            points
                .iter()
                .all(|p| p[0] < header.size[0] && p[1] < header.size[1]),
            "sample outside displayed image"
        );
        let thread_id = self.thread_id;
        let capture = Capture::start_with_device(
            self.device.clone(),
            Target::Window(self.viewer.hwnd()),
            CaptureOptions::default(),
            move || viewer::wake(thread_id),
        )?;
        self.sample = Some(Sample {
            id,
            points,
            header,
            capture,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        Ok(())
    }

    fn poll_sample(&mut self) -> Result<()> {
        let Some(sample) = self.sample.as_mut() else {
            return Ok(());
        };
        let frame = sample.capture.try_frame()?;
        if let Some(frame) = frame {
            let sample = self.sample.take().expect("sample exists");
            let pixels = frame.image().readback()?;
            let client = self.viewer.size()?;
            let origin = self.viewer.capture_client_origin()?;
            let mut actual = Vec::with_capacity(sample.points.len());
            for point in &sample.points {
                let mut capture_point = [0u32; 2];
                for axis in 0..2 {
                    let local = ((2 * u64::from(point[axis]) + 1) * u64::from(client[axis])
                        / (2 * u64::from(sample.header.size[axis])))
                        as i32;
                    capture_point[axis] = u32::try_from(local + origin[axis])
                        .context("viewer client outside capture bounds")?;
                }
                actual.push(capture_point);
            }
            let samples = sample_pixels(&pixels, frame.image().size(), &actual)?;
            let mapped: Vec<_> = sample
                .points
                .iter()
                .zip(samples)
                .map(|(point, mut value)| {
                    value["capture_point"] = value["point"].take();
                    value["point"] = json!(point);
                    value
                })
                .collect();
            emit(
                json!({"event":"sample","id":sample.id,"source":"presented","header":sample.header,"size":frame.image().size(),"client_size":client,"client_origin":origin,"points":mapped,"capture_timestamp_100ns":frame.timestamp_100ns()}),
            )?;
        } else if Instant::now() >= sample.deadline {
            let id = sample.id;
            self.sample = None;
            Self::error(
                id,
                "capture_timeout",
                "viewer capture produced no frame within 5 seconds",
            )?;
        }
        Ok(())
    }

    fn native(&mut self, event: viewer::Event) -> Result<()> {
        match event {
            viewer::Event::Command(line) => match commands::parse(line.trim()) {
                Ok(request) => {
                    let id = request.id;
                    if let Err(error) = self.command(request) {
                        Self::error(id, "command", format!("{error:#}"))?;
                    }
                }
                Err(error) => Self::error(0, "invalid_json", error)?,
            },
            viewer::Event::Action(action) => {
                use viewer::Action;
                match action {
                    Action::List => self.control(0, Control::ListWindows)?,
                    Action::SelectWindow(window_id) => self.select_window(0, Some(window_id))?,
                    Action::Attach => {
                        let window_id = self
                            .viewer
                            .selected_window()
                            .context("select a window first")?;
                        self.select_window(0, Some(window_id))?;
                    }
                    Action::Detach => {
                        self.remembered_window = None;
                        self.select_window(0, None)?;
                    }
                    Action::Focus => self.viewer.focus_surface()?,
                    Action::State => {
                        emit(
                            json!({"event":"state","connected":self.connected,"attachment":self.attachment,"switching":self.switching.busy(),"switching_to":self.switching.desired().and_then(|s|s.window),"epoch":self.epoch,"synchronized":self.keyboard.is_synchronized(),"frame":self.header,"focused":self.focused}),
                        )?;
                        self.control(0, Control::Status)?;
                    }
                    Action::Keyframe => self.control(
                        0,
                        Control::RequestKeyframe {
                            attachment: self.attached()?,
                        },
                    )?,
                    Action::Connect => {
                        ensure!(!self.connected, "already connected");
                        self.send(Outgoing::Connect(0))?;
                    }
                    Action::Disconnect => {
                        self.cancel_selection(
                            "disconnected",
                            "window selection cancelled by disconnect",
                        )?;
                        self.invalidate_input()?;
                        self.send(Outgoing::Disconnect(0))?;
                    }
                    Action::ClearLog => {}
                }
            }
            viewer::Event::Key(raw) => self.key(
                0,
                raw,
                self.focused && !self.arming && self.remote_foreground(),
            )?,
            viewer::Event::Focus(focused) => {
                self.focused = focused;
                if focused {
                    // SAFETY: read-only physical key state; never synthesizes local input.
                    self.keyboard.reconcile_released(
                        |key| unsafe { GetAsyncKeyState(i32::from(key.virtual_key)) } < 0,
                    );
                    // SAFETY: snapshot only blocks held keys until their native release.
                    let held = (8u16..=254)
                        .filter(|key| !matches!(*key, 0x10..=0x12 | 0xe5 | 0xe7))
                        .filter(|key| unsafe { GetAsyncKeyState(i32::from(*key)) } < 0)
                        .collect::<Vec<_>>();
                    self.keyboard.block_held(held);
                    if self.attachment.is_some() && !self.switching.busy() {
                        self.activate(0)?;
                    }
                } else if self.attachment.is_some() && !self.switching.busy() {
                    self.invalidate_input()?;
                    self.input(vec![0], InputCommand::Release, false)?;
                } else {
                    self.invalidate_input()?;
                }
                emit(json!({"event":"focus","focused":focused,"epoch":self.epoch}))?;
            }
            viewer::Event::Overflow => {
                if self.switching.busy() {
                    self.invalidate_input()?;
                    return Ok(());
                }
                self.reset_input(0)?;
                Self::error(
                    0,
                    "native_queue",
                    "native event queue overflow; input reset",
                )?;
            }
            viewer::Event::CaptureLost => {
                if self.attachment.is_some() && self.focused && !self.switching.busy() {
                    self.reset_input(0)?;
                }
            }
            viewer::Event::Close => self.running = false,
            event => {
                if !self.focused || self.switching.busy() {
                    return Ok(());
                }
                let Some(header) = &self.header else {
                    return Ok(());
                };
                let local = match event {
                    viewer::Event::Move(p)
                    | viewer::Event::Button(p, ..)
                    | viewer::Event::Wheel(p, ..) => p,
                    _ => unreachable!(),
                };
                let point = image_point(local, self.viewer.size()?, header.size);
                let release = matches!(event, viewer::Event::Button(_, _, false));
                if !release && point.is_none_or(|p| !in_client(p, header.size, &header.geometry)) {
                    // Captured title bars and shadows are visible, but are not client
                    // input coordinates. Never invalidate the remote epoch by hovering.
                    return Ok(());
                }
                let point = point.unwrap_or([0, 0]);
                let layout_revision = header.geometry.layout_revision;
                let size = header.size;
                let mapping_id = header.mapping_id;
                if !release
                    && !self.arming
                    && self.keyboard.is_synchronized()
                    && !self.remote_foreground()
                {
                    if matches!(event, viewer::Event::Button(_, _, true)) {
                        self.activate(0)?;
                    } else {
                        return Ok(());
                    }
                }
                if !self.keyboard.is_synchronized() || self.arming {
                    if let viewer::Event::Button(_, button, down) = event {
                        if down && !self.arming {
                            self.activate(0)?;
                        }
                        if self.arming
                            && (down
                                || self
                                    .deferred
                                    .iter()
                                    .any(|p| p.button == Some(button) && p.down)
                                || self.local_buttons.contains(&button))
                        {
                            if self.deferred.len() >= 16 {
                                self.invalidate_input()?;
                                self.input(vec![0], InputCommand::Release, false)?;
                                bail!("pending pointer gesture overflow; input released");
                            }
                            self.deferred.push_back(DeferredPointer {
                                attachment: self.attached()?,
                                layout_revision,
                                size,
                                point,
                                button: Some(button),
                                down,
                            });
                        }
                    } else if matches!(event, viewer::Event::Move(_))
                        && self.arming
                        && (!self.local_buttons.is_empty() || self.deferred.iter().any(|p| p.down))
                    {
                        if self.deferred.back().is_some_and(|p| p.button.is_none()) {
                            self.deferred.pop_back();
                        }
                        if self.deferred.len() >= 16 {
                            self.invalidate_input()?;
                            self.input(vec![0], InputCommand::Release, false)?;
                            bail!("pending pointer gesture overflow; input released");
                        }
                        self.deferred.push_back(DeferredPointer {
                            attachment: self.attached()?,
                            layout_revision,
                            size,
                            point,
                            button: None,
                            down: false,
                        });
                    }
                    return Ok(());
                }
                let epoch = self.epoch;
                let command = match event {
                    viewer::Event::Move(_) => InputCommand::PointerMove {
                        epoch,
                        mapping_id,
                        point,
                    },
                    viewer::Event::Button(_, button, down) => {
                        if !down && !self.local_buttons.contains(&button) {
                            return Ok(());
                        }
                        if down {
                            self.local_buttons.push(button);
                        } else {
                            self.local_buttons.retain(|b| *b != button);
                        }
                        InputCommand::Button {
                            epoch,
                            mapping_id,
                            point,
                            button: button.into(),
                            down,
                        }
                    }
                    viewer::Event::Wheel(_, delta, horizontal) => InputCommand::Wheel {
                        epoch,
                        mapping_id,
                        point,
                        delta,
                        horizontal,
                    },
                    _ => unreachable!(),
                };
                self.input(vec![0], command, false)?;
            }
        }
        Ok(())
    }

    fn flush_pointer(&mut self) -> Result<()> {
        if self
            .activation_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.invalidate_input()?;
            if self.attachment.is_some() {
                self.input(vec![0], InputCommand::Release, false)?;
            }
            Self::error(
                0,
                "activation_timeout",
                "no confirmed input mapping within 5 seconds; click to retry",
            )?;
            return Ok(());
        }
        if self.click_fallback {
            let Some(header) = &self.header else {
                return Ok(());
            };
            if header.mapping_id <= self.activation_mapping
                || self.windows.iter().any(|w| {
                    Some(w.window_id) == self.attachment.as_ref().map(|a| a.window_id)
                        && w.geometry.input_revision > header.geometry.input_revision
                })
            {
                return Ok(());
            }
            let pointer = self
                .deferred
                .front()
                .context("activation click was cancelled")?;
            if pointer.layout_revision != header.geometry.layout_revision
                || pointer.size != header.size
            {
                self.invalidate_input()?;
                self.input(vec![0], InputCommand::Release, false)?;
                Self::error(
                    0,
                    "gesture_cancelled",
                    "image layout changed before activation click",
                )?;
                return Ok(());
            }
            let pointer = self.deferred.pop_front().expect("initial DOWN checked");
            self.begin_click(
                0,
                pointer.point,
                pointer.button.context("activation requires a button")?,
            )?;
            return Ok(());
        }
        if !self.arming || !self.keyboard.is_synchronized() {
            return Ok(());
        }
        // Accepted activation DOWN is already owned. Its real UP must not wait
        // for foreground/video confirmation, including apps that refuse activation.
        if self.click_bootstrap {
            let can_replay = self.remote_foreground()
                && self.header.as_ref().is_some_and(|header| {
                    header.mapping_id > self.activation_mapping
                        && !self.windows.iter().any(|w| {
                            Some(w.window_id) == self.attachment.as_ref().map(|a| a.window_id)
                                && w.geometry.input_revision > header.geometry.input_revision
                        })
                });
            // A drag/chord that ended before activation cannot be replayed safely.
            // Cancel it instead of trapping an owned UP behind unsendable motion.
            if !can_replay
                && self.deferred.iter().enumerate().any(|(index, pointer)| {
                    index > 0
                        && !pointer.down
                        && pointer
                            .button
                            .is_some_and(|button| self.local_buttons.contains(&button))
                })
            {
                self.invalidate_input()?;
                self.input(vec![0], InputCommand::Release, false)?;
                Self::error(
                    0,
                    "gesture_cancelled",
                    "gesture ended before activation; held input released",
                )?;
                return Ok(());
            }
            while self
                .deferred
                .front()
                .is_some_and(|p| p.button.is_some() && !p.down)
            {
                let pointer = self.deferred.pop_front().expect("UP checked");
                let button = pointer.button.expect("button checked");
                if self.local_buttons.contains(&button) {
                    let mapping_id = self
                        .header
                        .as_ref()
                        .context("no release mapping")?
                        .mapping_id;
                    self.input(
                        vec![0],
                        InputCommand::Button {
                            epoch: self.epoch,
                            mapping_id,
                            point: pointer.point,
                            button: button.into(),
                            down: false,
                        },
                        false,
                    )?;
                    self.local_buttons.retain(|b| *b != button);
                }
            }
        }
        let Some(header) = self.header.clone() else {
            return Ok(());
        };
        if header.mapping_id <= self.activation_mapping {
            return Ok(());
        }
        let window_id = self.attachment.as_ref().map(|a| a.window_id);
        if self
            .windows
            .iter()
            .find(|w| Some(w.window_id) == window_id)
            .is_some_and(|w| w.geometry.input_revision > header.geometry.input_revision)
        {
            return Ok(());
        }
        if self.deferred.is_empty() {
            self.arming = false;
            self.activation_deadline = None;
            return Ok(());
        }
        if !self.remote_foreground() {
            return Ok(());
        }
        if !self.focused
            || self.deferred.iter().any(|p| {
                Some(p.attachment) != self.attachment.as_ref().map(|a| a.id)
                    || p.layout_revision != header.geometry.layout_revision
                    || p.size != header.size
            })
        {
            self.invalidate_input()?;
            if self.attachment.is_some() {
                self.input(vec![0], InputCommand::Release, false)?;
            }
            Self::error(
                0,
                "gesture_cancelled",
                "focus or image layout changed during activation",
            )?;
            return Ok(());
        }
        self.arming = false;
        self.activation_deadline = None;
        while let Some(pointer) = self.deferred.pop_front() {
            let Some(button) = pointer.button else {
                self.input(
                    vec![0],
                    InputCommand::PointerMove {
                        epoch: self.epoch,
                        mapping_id: header.mapping_id,
                        point: pointer.point,
                    },
                    false,
                )?;
                continue;
            };
            if pointer.down {
                self.local_buttons.push(button);
            } else {
                self.local_buttons.retain(|b| *b != button);
            }
            self.input(
                vec![0],
                InputCommand::Button {
                    epoch: self.epoch,
                    mapping_id: header.mapping_id,
                    point: pointer.point,
                    button: button.into(),
                    down: pointer.down,
                },
                false,
            )?;
        }
        Ok(())
    }
}

fn request_id(event: &ServerEvent) -> Option<u64> {
    match event {
        ServerEvent::Windows { request_id, .. }
        | ServerEvent::Attached { request_id, .. }
        | ServerEvent::Detached { request_id, .. }
        | ServerEvent::Active { request_id, .. }
        | ServerEvent::Resized { request_id, .. }
        | ServerEvent::KeyframeRequested { request_id, .. }
        | ServerEvent::Status { request_id, .. }
        | ServerEvent::InputAck { request_id, .. } => Some(*request_id),
        ServerEvent::Error { request_id, .. } => *request_id,
        _ => None,
    }
}

fn sample_pixels(pixels: &[u8], size: [u32; 2], points: &[[u32; 2]]) -> Result<Vec<Value>> {
    ensure!(
        !points.is_empty() && points.len() <= 64,
        "sample requires 1..=64 points"
    );
    points
        .iter()
        .map(|point| {
            ensure!(
                point[0] < size[0] && point[1] < size[1],
                "sample point outside image"
            );
            let offset = (point[1] as usize * size[0] as usize + point[0] as usize) * 4;
            Ok(json!({"point":point,"bgra":&pixels[offset..offset+4]}))
        })
        .collect()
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
    // SAFETY: the main thread owns decoder, capture and window lifetimes until teardown.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let _apartment = Apartment;
    let viewer = Viewer::new(arguments.no_activate)?;
    let device = Device::new(if arguments.software {
        DevicePolicy::Warp
    } else {
        DevicePolicy::Hardware
    })?;
    let decoder_options = DecoderOptions {
        backend: if arguments.software {
            DecoderBackend::Software
        } else {
            DecoderBackend::D3d11
        },
        ..DecoderOptions::default()
    };
    let decoder = Decoder::new(device.clone(), decoder_options.clone())?;
    // SAFETY: query the owning GUI thread after CreateWindow established its message queue.
    let thread_id = unsafe { GetCurrentThreadId() };
    let (event_sender, mut event_receiver) = mpsc::channel(128);
    let events = Events {
        sender: event_sender,
        thread_id,
    };
    let frames = Arc::new(Mutex::new(FrameQueue::new()));
    let (network, worker) = network::start(
        arguments.address,
        arguments.identity,
        events.clone(),
        frames.clone(),
    )?;
    if arguments.stdio {
        stdin(events)?;
    }
    let mut client = Client {
        viewer,
        device,
        decoder,
        decoder_options,
        cancellation: Cancellation::new()?,
        presenter: None,
        image: None,
        header: None,
        sample: None,
        network,
        frames,
        thread_id,
        connected: false,
        session_id: None,
        attachment: None,
        switching: AttachmentSwitch::default(),
        remembered_window: arguments.attach,
        wire_id: 0,
        pending: HashMap::new(),
        keyboard: Keyboard::new(),
        keys: VecDeque::new(),
        epoch: 0,
        focused: false,
        buttons: Vec::new(),
        local_buttons: Vec::new(),
        activation: None,
        arming: false,
        activation_mapping: 0,
        activation_deadline: None,
        click_bootstrap: false,
        click_fallback: false,
        deferred: VecDeque::new(),
        windows: Vec::new(),
        last_status: String::new(),
        recovery_requested: None,
        rendered: 0,
        running: true,
    };
    emit(
        json!({"event":"ready","viewer_hwnd":format!("0x{:X}",client.viewer.hwnd().0 as usize),"surface_hwnd":format!("0x{:X}",client.viewer.surface_hwnd().0 as usize),"backend":if arguments.software{"software"}else{"d3d11"}}),
    )?;
    client.send(Outgoing::Connect(0))?;
    let result = (|| -> Result<()> {
        while client.running {
            let mut message = MSG::default();
            // SAFETY: dispatch only this owning thread's native messages, with no pointer rewriting.
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    if message.message == WM_QUIT {
                        client.running = false;
                        break;
                    }
                    if client.viewer.local_message(&message) {
                        continue;
                    }
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            for event in viewer::drain() {
                if let Err(error) = client.native(event) {
                    Client::error(0, "native_input", format!("{error:#}"))?;
                }
            }
            for _ in 0..128 {
                match event_receiver.try_recv() {
                    Ok(event) => client.incoming(event)?,
                    Err(_) => break,
                }
            }
            client.frame()?;
            client.flush_pointer()?;
            client.refresh_status();
            if let Err(error) = client.poll_sample() {
                let id = client.sample.take().map_or(0, |s| s.id);
                Client::error(id, "viewer_capture", format!("{error:#}"))?;
            }
            if !client.running {
                break;
            }
            let deadline = client
                .pending
                .values()
                .map(|p| p.started + Duration::from_secs(10))
                .chain(client.sample.as_ref().map(|s| s.deadline))
                .chain(client.activation_deadline)
                .min();
            if client
                .pending
                .values()
                .any(|p| p.started.elapsed() >= Duration::from_secs(10))
            {
                Client::error(
                    0,
                    "request_timeout",
                    "server acknowledgment deadline exceeded; closing connection",
                )?;
                client.send(Outgoing::Disconnect(0))?;
                for pending in client.pending.drain().map(|(_, pending)| pending) {
                    for id in pending.ids {
                        if id != 0 {
                            Client::error(
                                id,
                                "request_timeout",
                                "connection retired after missing acknowledgment",
                            )?;
                        }
                    }
                }
            }
            if (client.sample.is_none()
                && client.attachment.is_some()
                && !client.switching.busy()
                && client.frames.lock().expect("frame queue poisoned").len() > 0)
                || !event_receiver.is_empty()
            {
                continue;
            }
            let timeout = deadline.map_or(u32::MAX, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(u32::MAX - 1)) as u32
            });
            ensure!(
                // SAFETY: no handle array; posted notifications wake this owning thread.
                unsafe {
                    MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                } != WAIT_FAILED,
                "viewer message wait failed"
            );
        }
        Ok(())
    })();
    let _ = client.cancellation.cancel();
    // Drop the bounded sender on failure as well, so host disconnect cleanup always runs.
    let _ = client.network.try_send(Outgoing::Quit);
    drop(client);
    drop(event_receiver);
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("network worker panicked"))?;
    result
}
