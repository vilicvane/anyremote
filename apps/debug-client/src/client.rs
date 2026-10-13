use crate::{
    commands::{self, Command, Request},
    frame_queue::FrameQueue,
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
}

fn emit(value: Value) -> Result<()> {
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
            _ => bail!("unknown argument {argument}"),
        }
    }
    Ok(Some(Arguments {
        address: address.context("--connect required")?,
        identity: identity.context("--identity required")?,
        software,
        no_activate,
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
    remembered_window: Option<u64>,
    wire_id: u64,
    pending: HashMap<u64, Pending>,
    keyboard: Keyboard,
    keys: VecDeque<(KeyboardEvent, u64)>,
    epoch: u64,
    focused: bool,
    buttons: Vec<anyremote_input::Button>,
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
        self.send(Outgoing::Control(ControlRequest { id: wire, command }))
    }

    fn input(&mut self, ids: Vec<u64>, command: InputCommand, keyboard: bool) -> Result<()> {
        let attachment = self.attached()?;
        let wire = self.next_id(ids, keyboard)?;
        self.send(Outgoing::Input(InputRequest {
            id: wire,
            attachment,
            command,
        }))
    }

    fn attached(&self) -> Result<u64> {
        self.attachment
            .as_ref()
            .map(|a| a.id)
            .context("no active attachment")
    }

    fn error(id: u64, code: &str, error: impl std::fmt::Display) -> Result<()> {
        emit(json!({"event":"error","id":id,"code":code,"message":error.to_string()}))
    }

    fn invalidate_input(&mut self) -> Result<KeyboardEvent> {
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
            forwarding && self.connected && self.attachment.is_some(),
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
                && self.sample.as_ref().is_none_or(|s| s.id != id),
            "duplicate pending request id"
        );
        match request.command {
            Command::List => self.control(id, Control::ListWindows)?,
            Command::Attach { window_id } => {
                ensure!(
                    self.attachment.is_none(),
                    "detach before attaching another window"
                );
                self.control(id, Control::Attach { window_id })?;
            }
            Command::Detach => {
                self.remembered_window = None;
                let attachment = self.attached()?;
                self.invalidate_input()?;
                self.control(id, Control::Detach { attachment })?;
            }
            Command::Focus => self.control(
                id,
                Control::Activate {
                    attachment: self.attached()?,
                },
            )?,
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
                    json!({"event":"state","id":id,"connected":self.connected,"attachment":self.attachment,"epoch":self.epoch,"synchronized":self.keyboard.is_synchronized(),"frame":self.header,"queued":queue.len(),"dropped":queue.dropped(),"pending":self.pending.len(),"focused":self.focused}),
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
        self.header = None;
        self.image = None;
        self.sample = None;
        self.frames.lock().expect("frame queue poisoned").clear();
        self.decoder = Decoder::new(self.device.clone(), self.decoder_options.clone())?;
        self.recovery_requested = None;
        Ok(())
    }

    fn server(&mut self, event: ServerEvent) -> Result<()> {
        let wire = request_id(&event);
        let pending = wire.and_then(|id| self.pending.remove(&id));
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
                if self.attachment.is_none()
                    && let Some(window_id) = self.remembered_window
                {
                    self.control(0, Control::Attach { window_id })?;
                }
            }
            ServerEvent::Attached { attachment, .. } => {
                // Control and video use independent QUIC streams. Preserve an initial
                // IDR that reached the bounded media queue before this attach reply.
                self.invalidate_input()?;
                self.header = None;
                self.image = None;
                self.decoder = Decoder::new(self.device.clone(), self.decoder_options.clone())?;
                self.recovery_requested = None;
                self.remembered_window = Some(attachment.window_id);
                self.attachment = Some(attachment.clone());
            }
            ServerEvent::Detached { attachment, .. }
                if Some(*attachment) == self.attachment.as_ref().map(|a| a.id) =>
            {
                self.clear_attachment()?
            }
            ServerEvent::Active { attachment, .. }
                if Some(*attachment) == self.attachment.as_ref().map(|a| a.id) =>
            {
                self.reset_input(0)?
            }
            ServerEvent::InputAck {
                attachment,
                sequence,
                state,
                buttons,
                ..
            } if Some(*attachment) == self.attachment.as_ref().map(|a| a.id) => {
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
                self.clear_attachment()?;
            }
            ServerEvent::Error { .. }
                if pending
                    .as_ref()
                    .is_some_and(|p| p.keyboard && p.epoch == self.epoch) =>
            {
                self.invalidate_input()?;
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
        if self.recovery_requested != Some(revision)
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
        if self.sample.is_some() || self.attachment.is_none() {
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
                self.viewer.hwnd(),
                header.size,
            )?);
        }
        self.presenter
            .as_mut()
            .expect("presenter initialized")
            .present(decoded.image())?;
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
            viewer::Event::Key(raw) => self.key(0, raw, self.focused)?,
            viewer::Event::Focus(focused) => {
                self.focused = focused;
                if focused {
                    // SAFETY: read-only physical key state; never synthesizes local input.
                    self.keyboard.reconcile_released(
                        |key| unsafe { GetAsyncKeyState(i32::from(key.virtual_key)) } < 0,
                    );
                    // SAFETY: snapshot only blocks held keys until their native release.
                    let held = (1u16..=254)
                        .filter(|key| unsafe { GetAsyncKeyState(i32::from(*key)) } < 0)
                        .collect::<Vec<_>>();
                    self.keyboard.block_held(held);
                    if let Some(attachment) = self.attachment.as_ref().map(|a| a.id) {
                        self.control(0, Control::Activate { attachment })?;
                    }
                } else if self.attachment.is_some() {
                    self.invalidate_input()?;
                    self.input(vec![0], InputCommand::Release, false)?;
                } else {
                    self.invalidate_input()?;
                }
                emit(json!({"event":"focus","focused":focused,"epoch":self.epoch}))?;
            }
            viewer::Event::Overflow => {
                self.reset_input(0)?;
                Self::error(
                    0,
                    "native_queue",
                    "native event queue overflow; input reset",
                )?;
            }
            viewer::Event::CaptureLost => {
                if self.attachment.is_some() && self.keyboard.is_synchronized() {
                    self.reset_input(0)?;
                }
            }
            viewer::Event::Close => self.running = false,
            event => {
                if !self.focused || !self.keyboard.is_synchronized() {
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
                let Some(point) = image_point(local, self.viewer.size()?, header.size) else {
                    if matches!(event, viewer::Event::Button(_, _, false)) {
                        self.reset_input(0)?;
                    }
                    return Ok(());
                };
                let (epoch, mapping_id) = self.pointer_context(point)?;
                let command = match event {
                    viewer::Event::Move(_) => InputCommand::PointerMove {
                        epoch,
                        mapping_id,
                        point,
                    },
                    viewer::Event::Button(_, button, down) => InputCommand::Button {
                        epoch,
                        mapping_id,
                        point,
                        button: button.into(),
                        down,
                    },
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
    stdin(events)?;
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
        remembered_window: None,
        wire_id: 0,
        pending: HashMap::new(),
        keyboard: Keyboard::new(),
        keys: VecDeque::new(),
        epoch: 0,
        focused: false,
        buttons: Vec::new(),
        recovery_requested: None,
        rendered: 0,
        running: true,
    };
    emit(
        json!({"event":"ready","viewer_hwnd":format!("0x{:X}",client.viewer.hwnd().0 as usize),"backend":if arguments.software{"software"}else{"d3d11"}}),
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
