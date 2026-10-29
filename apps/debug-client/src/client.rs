use crate::{
    attachment_switch::SelectionTarget,
    commands::{self, Command, Request},
    core::{ClientCore, Effect},
    frame_queue::FrameQueue,
    input_gate::in_view,
    input_state::{Pointer, PointerEffect},
    mapping::image_point,
    network::{self, Events, Incoming, Outgoing},
    video_view::VideoView,
    viewer::{self, Viewer},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_input::RawKey;
use anyremote_session::Command as Control;
use anyremote_windows_graphics::{Device, DevicePolicy};
use anyremote_windows_video::{DecoderBackend, DecoderOptions};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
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

struct Client {
    core: ClientCore,
    video: VideoView,
    network: mpsc::Sender<Outgoing>,
    frames: Arc<Mutex<FrameQueue>>,
    thread_id: u32,
    last_status: String,
    running: bool,
    // GPU resources and sample capture are dropped before their target HWND.
    viewer: Viewer,
}

impl Client {
    fn send(&mut self, outgoing: Outgoing) -> Result<()> {
        if let Err(error) = self.network.try_send(outgoing) {
            self.running = false;
            bail!("network command queue unavailable; connection will close: {error}");
        }
        Ok(())
    }
    fn error(id: u64, code: &str, error: impl std::fmt::Display) -> Result<()> {
        emit(json!({"event":"error","id":id,"code":code,"message":error.to_string()}))
    }
    fn apply_effects(&mut self) -> Result<()> {
        for effect in self.core.take_effects() {
            match effect {
                Effect::Control(request) => self.send(Outgoing::Control(request))?,
                Effect::Input(request) => self.send(Outgoing::Input(request))?,
                Effect::Connect(id) => self.send(Outgoing::Connect(id))?,
                Effect::Disconnect(id) => self.send(Outgoing::Disconnect(id))?,
                Effect::ClearVideo { queue } => {
                    self.video.clear(queue)?;
                    self.viewer.clear_surface();
                }
                Effect::SelectWindow(window) => {
                    self.viewer.select_view(SelectionTarget::Window(window))
                }
                Effect::SelectDisplay(display) => {
                    self.viewer.select_view(SelectionTarget::Desktop(display))
                }
                Effect::WindowsChanged => self.viewer.set_views(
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
                Effect::Log(value) => emit(value)?,
            }
        }
        let update = self.video.take_update();
        self.apply_video(update)
    }
    fn apply_video(&mut self, update: crate::video_view::VideoUpdate) -> Result<()> {
        for event in update.events {
            emit(event)?;
        }
        if update.presented {
            self.viewer.surface_presented();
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
        if self.core.is_desktop() {
            let header = self
                .video
                .header()
                .context("desktop focus requires a presented frame")?;
            return self.core.focus_desktop(id, header, Instant::now());
        }
        self.core.activate(
            id,
            self.video.header().map_or(0, |h| h.mapping_id),
            Instant::now(),
        )
    }
    fn begin_click(
        &mut self,
        id: u64,
        point: [i32; 2],
        button: anyremote_input::Button,
    ) -> Result<()> {
        self.core.attached()?;
        let header = self.video.header().context("no displayed frame mapping")?;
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
            && self.core.remote_allowed()
            && self.core.attachment.is_some()
            && !self.core.switching.busy()
            && !self.core.input.arming();
        match self.core.input.observe(id, raw, forwarding) {
            Ok(true) => self.core.flush_keys(Instant::now()),
            Ok(false) => {
                if id != 0 {
                    emit(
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
        let attachment = self.core.attached()?;
        ensure!(
            self.core.input.synchronized(),
            "input reset not acknowledged"
        );
        ensure!(
            release || !self.core.input.arming(),
            "input is waiting for a fresh presented mapping"
        );
        let header = self.video.header().context("no displayed frame mapping")?;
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
            emit(json!({"event":"input_ignored","id":id,"epoch":self.core.input.epoch()}))?;
        }
        Ok(())
    }
    /// JSON and toolbar/list intents enter this same dispatcher. Local focus is
    /// deliberately a separate native intent; Focus requests remote activation.
    fn command(&mut self, Request { id, command }: Request) -> Result<()> {
        ensure!(
            !self.core.duplicate(id) && (id == 0 || self.video.sample_id() != Some(id)),
            "duplicate pending command id"
        );
        let now = Instant::now();
        match command {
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
                self.core.return_local(id, expected_revision, now)?
            }
            Command::List => {
                self.core.control(id, Control::ListWindows, now)?;
                self.core.control(0, Control::ListDisplays, now)?;
            }
            Command::Displays => {
                self.core.control(id, Control::ListDisplays, now)?;
            }
            Command::Desktop { display_id } => self.core.select_desktop(id, display_id, now)?,
            Command::Attach { window_id } => self.core.select(id, Some(window_id), now)?,
            Command::Detach => self.core.select(id, None, now)?,
            Command::Focus => self.activate(id)?,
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
                let queue = self.frames.lock().expect("frame queue poisoned");
                emit(
                    json!({"event":"state","id":id,"connected":self.core.connected(),"attachment":self.core.attachment,
                    "switching":self.core.switching.busy(),"switching_to":self.core.switching.desired().and_then(|s|s.target),
                    "epoch":self.core.input.epoch(),"synchronized":self.core.input.synchronized(),"arming":self.core.input.arming(),"frame":self.video.header(),"windows":self.core.windows,
                    "displays":self.core.displays,"apps":self.core.apps,"launchers":self.core.launchers,"windows_session":self.core.windows_session(),"remote_allowed":self.core.remote_allowed(),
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
                self.core
                    .text(id, anyremote_session::TextCommand::Open { window_id }, now)?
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
                self.viewer.resize(size)?;
                emit(json!({"event":"view","id":id,"size":self.viewer.size()?}))?;
            }
            Command::Sample { points } => self.video.sample_decoded(id, &points)?,
            Command::SamplePresented { points } => {
                self.video
                    .start_sample(id, points, &self.viewer, self.thread_id)?
            }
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
                self.core.on_connected();
                emit(json!({"event":"connected","id":id,"peer":peer}))?;
            }
            Incoming::Disconnected { id, reason } => {
                self.core.on_disconnected(&reason)?;
                emit(json!({"event":"disconnected","id":id,"reason":reason}))?;
            }
            Incoming::Server(event) => self.core.server(*event, Instant::now())?,
            Incoming::MediaError(error) => Self::error(0, "media", error)?,
            Incoming::EndOfInput => self.running = false,
        }
        self.apply_effects()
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
                let command = match action {
                    Action::List => Some(Command::List),
                    Action::SelectView(target) => Some(selection_command(target)),
                    Action::Attach => Some(selection_command(
                        self.viewer
                            .selected_view()
                            .context("select an APP or desktop first")?,
                    )),
                    Action::Detach => Some(Command::Detach),
                    Action::State => Some(Command::State),
                    Action::Keyframe => Some(Command::Keyframe),
                    Action::Connect => Some(Command::Reconnect),
                    Action::Disconnect => Some(Command::Disconnect),
                    Action::Focus => {
                        self.viewer.focus_surface()?;
                        None
                    }
                    Action::ClearLog => None,
                };
                if let Some(command) = command {
                    self.command(Request { id: 0, command })?;
                }
            }
            viewer::Event::Key(raw) => self.key(
                0,
                raw,
                self.core.input.focused() && !self.core.input.arming() && self.core.foreground(),
            )?,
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
                    self.core.release(Instant::now())?;
                }
                emit(json!({"event":"focus","focused":focused,"epoch":self.core.input.epoch()}))?;
            }
            viewer::Event::Overflow => {
                self.core.release(Instant::now())?;
                Self::error(
                    0,
                    "native_queue",
                    "native event queue overflow; input released",
                )?;
            }
            viewer::Event::CaptureLost => {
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
        if !self.core.remote_allowed() || !self.core.input.focused() || self.core.switching.busy() {
            return Ok(());
        }
        let Some(header) = self.video.header().cloned() else {
            return Ok(());
        };
        let local = match event {
            viewer::Event::Move(p) | viewer::Event::Button(p, ..) | viewer::Event::Wheel(p, ..) => {
                p
            }
            _ => unreachable!(),
        };
        let point = image_point(local, self.viewer.size()?, header.size);
        let release = matches!(event, viewer::Event::Button(_, _, false));
        // APP views exclude nonclient pixels; an owned UP may be outside either view.
        if !release && point.is_none_or(|p| !in_view(p, header.size, &header.mapping)) {
            return Ok(());
        }
        let point = point.unwrap_or([0, 0]);
        let pointer = match event {
            viewer::Event::Move(_) => Pointer::Move(point),
            viewer::Event::Button(_, button, down) => Pointer::Button {
                point,
                button,
                down,
            },
            viewer::Event::Wheel(_, delta, horizontal) => Pointer::Wheel {
                point,
                delta,
                horizontal,
            },
            _ => unreachable!(),
        };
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
                && let Err(error) = self.core.input.queue_pointer(&header, pointer)
            {
                self.core.release(Instant::now())?;
                return Err(error);
            }
            return Ok(());
        }
        self.pointer(0, pointer)
    }
    fn flush_pointer(&mut self) -> Result<()> {
        if !self.core.remote_allowed() {
            return self.apply_effects();
        }
        self.core
            .resume_input(self.video.header(), Instant::now())?;
        let effects = self.core.input.poll(
            self.video.header(),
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
                    Self::error(0, reason, "input handshake cancelled; held input released")?;
                }
            }
        }
        self.apply_effects()
    }
    fn refresh_status(&mut self) {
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
            self.video.rendered(),
            self.core.pending_count()
        );
        if status != self.last_status {
            self.viewer.set_status(&status);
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
    // SAFETY: query the owning GUI thread after CreateWindow established its message queue.
    let thread_id = unsafe { GetCurrentThreadId() };
    let (event_sender, mut event_receiver) = mpsc::channel(128);
    let events = Events {
        sender: event_sender,
        wake: Arc::new(move || viewer::wake(thread_id)),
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
        core: ClientCore::new(arguments.attach),
        video: VideoView::new(device, decoder_options, frames.clone())?,
        network,
        frames,
        thread_id,
        last_status: String::new(),
        running: true,
        viewer,
    };
    emit(
        json!({"event":"ready","viewer_hwnd":format!("0x{:X}",client.viewer.hwnd().0 as usize),"surface_hwnd":format!("0x{:X}",client.viewer.surface_hwnd().0 as usize),"backend":if arguments.software{"software"}else{"d3d11"}}),
    )?;
    client.core.connect(0)?;
    client.apply_effects()?;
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
                // A failed adapter operation can still queue required cleanup.
                client.apply_effects()?;
            }
            for _ in 0..128 {
                match event_receiver.try_recv() {
                    Ok(event) => client.incoming(event)?,
                    Err(_) => break,
                }
            }
            let attachment = (client.core.remote_allowed() && !client.core.switching.busy())
                .then_some(client.core.attachment.as_ref())
                .flatten();
            let update = client.video.tick(attachment, &client.viewer)?;
            client.apply_video(update)?;
            client.flush_pointer()?;
            client.refresh_status();
            if !client.running {
                break;
            }
            client.core.timeout(Instant::now())?;
            client.apply_effects()?;
            let deadline = [
                client.core.deadline(),
                client.video.deadline(),
                client.core.input.deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            if (!client.video.has_sample()
                && client.core.attachment.is_some()
                && !client.core.switching.busy()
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
    // Drop the bounded sender on failure as well, so host disconnect cleanup always runs.
    let _ = client.network.try_send(Outgoing::Quit);
    drop(client);
    drop(event_receiver);
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("network worker panicked"))?;
    result
}
