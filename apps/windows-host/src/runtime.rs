use anyhow::{Context, Result, ensure};
use anyremote_session::{
    Attachment, Button, Command, ControlRequest, ErrorCode, Geometry, InputCommand, InputRequest,
    KeyboardState, LeaseState, ServerEvent, SessionState, WindowInfo,
    media::{VideoFrame, VideoHeader},
};
use anyremote_windows_capture::{
    Capture, Frame as CaptureFrame, Options as CaptureOptions, Target,
};
use anyremote_windows_control::{
    ClientPoint, InputController, TrackedWindow, WindowSnapshot, WindowTracker,
};
use anyremote_windows_graphics::{Device, DevicePolicy, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, Encoder, EncoderBackend, EncoderOptions, FrameTiming,
    StreamDescription, Wait,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED},
    System::Threading::{GetCurrentThreadId, INFINITE},
    UI::WindowsAndMessaging::*,
};

use crate::{fixture::Fixture, native};

const WAKE: u32 = WM_APP + 41;
const MAP_HISTORY: usize = 64;

pub(crate) enum Message {
    Connect {
        peer: String,
        events: mpsc::Sender<ServerEvent>,
        media: mpsc::Sender<VideoFrame>,
        cancellation: Cancellation,
        result: oneshot::Sender<u64>,
    },
    Control {
        connection: u64,
        request: ControlRequest,
    },
    Input {
        connection: u64,
        request: InputRequest,
    },
    Disconnect {
        connection: u64,
    },
    MediaSent {
        connection: u64,
        attachment: u64,
        delivered: bool,
    },
    Stop,
}

#[derive(Clone)]
pub(crate) struct Bridge {
    sender: mpsc::Sender<Message>,
    thread_id: u32,
    pub(crate) session_id: u64,
    pub(crate) targets: Vec<serde_json::Value>,
}
impl Bridge {
    pub(crate) async fn send(&self, message: Message) -> Result<()> {
        self.sender
            .send(message)
            .await
            .context("Windows host has stopped")?;
        native::wake_thread(self.thread_id, WAKE);
        Ok(())
    }
}

pub(crate) struct Settings {
    pub(crate) windows: Vec<usize>,
    pub(crate) fixture: bool,
    pub(crate) software: bool,
}

struct Client {
    events: mpsc::Sender<ServerEvent>,
    media: mpsc::Sender<VideoFrame>,
    cancellation: Cancellation,
}
#[derive(Clone)]
struct Mapping {
    id: u64,
    snapshot: WindowSnapshot,
    origin: [i32; 2],
}
struct RawFrame {
    image: Image,
    captured: i64,
    snapshot: WindowSnapshot,
    origin: [i32; 2],
}
struct CandidateFrame {
    frame: CaptureFrame,
    snapshot: WindowSnapshot,
}
struct Active {
    identity: Attachment,
    target: TrackedWindow,
    capture: Capture,
    input: InputController,
    encoder: Option<Encoder>,
    generation: u64,
    sequence_time: i64,
    next_mapping: u64,
    mappings: VecDeque<Mapping>,
    raw: Option<RawFrame>,
    candidate: Option<CandidateFrame>,
    dirty: bool,
    in_flight: bool,
    force_keyframe: bool,
    previous: WindowSnapshot,
}

struct Runtime {
    tracker: WindowTracker,
    targets: HashMap<u64, TrackedWindow>,
    clients: HashMap<u64, Client>,
    state: SessionState,
    active: Option<Active>,
    device: Arc<Device>,
    software: bool,
    diagnostics: bool,
    thread_id: u32,
    failed_clients: Vec<u64>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        for client in self.clients.values() {
            let _ = client.cancellation.cancel();
        }
        if let Some(mut active) = self.active.take() {
            if let Err(error) = active.input.release_all() {
                eprintln!("native input cleanup during runtime teardown: {error}");
            }
            // Drop the controller while its tracker and desktop observation are still live.
            drop(active);
        }
    }
}

pub(crate) fn run(
    settings: Settings,
    ready: std::sync::mpsc::SyncSender<Result<Bridge>>,
) -> Result<()> {
    let _apartment = native::Apartment::new()?;
    let initialized = (|| -> Result<_> {
        let dpi = native::PhysicalPixels::new()?;
        // SAFETY: initialize this runtime's queue before callbacks or network tasks post wakeups.
        let thread_id = unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        };
        let fixture = settings.fixture.then(Fixture::new).transpose()?;
        let tracker = WindowTracker::new()?;
        let mut targets = HashMap::new();
        let mut handles = settings.windows;
        if let Some(fixture) = &fixture {
            handles.extend(fixture.windows().iter().map(|h| h.0 as usize));
        }
        ensure!(
            !handles.is_empty(),
            "provide at least one --window HWND or --fixture"
        );
        for hwnd in handles {
            let target = tracker.track(HWND(hwnd as *mut _))?;
            eprintln!(
                "{}",
                serde_json::json!({"event":"target","window_id":target.id().value(),"hwnd":hwnd})
            );
            targets.insert(target.id().value(), target);
        }
        let device = Device::new(if settings.software {
            DevicePolicy::Warp
        } else {
            DevicePolicy::Hardware
        })?;
        let session_id =
            u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())?.max(1);
        let ready_targets=targets.values().map(|target|serde_json::json!({"window_id":target.id().value(),"hwnd":target.hwnd().0 as usize})).collect();
        let runtime = Runtime {
            tracker,
            targets,
            clients: HashMap::new(),
            state: SessionState::new(session_id)?,
            active: None,
            device,
            software: settings.software,
            diagnostics: settings.fixture,
            thread_id,
            failed_clients: Vec::new(),
        };
        let (sender, receiver) = mpsc::channel(64);
        Ok((
            dpi,
            fixture,
            runtime,
            receiver,
            Bridge {
                sender,
                thread_id,
                session_id,
                targets: ready_targets,
            },
        ))
    })();
    let (_dpi, _fixture, mut runtime, mut receiver, bridge) = match initialized {
        Ok(value) => value,
        Err(error) => {
            let message = format!("{error:#}");
            let _ = ready.send(Err(error));
            anyhow::bail!("{message}");
        }
    };
    if ready.send(Ok(bridge)).is_err() {
        return Ok(());
    }
    loop {
        let mut stop = false;
        for _ in 0..64 {
            let Ok(message) = receiver.try_recv() else {
                break;
            };
            if matches!(message, Message::Stop) {
                stop = true;
                break;
            }
            runtime.message(message);
        }
        if stop {
            break;
        }
        // SAFETY: dispatch only this thread's messages, including native WGC item lifecycle.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    stop = true;
                    break;
                }
                DispatchMessageW(&msg);
            }
        }
        if stop {
            break;
        }
        runtime.observe();
        runtime.video();
        for connection in std::mem::take(&mut runtime.failed_clients) {
            runtime.disconnect(connection);
        }
        if !receiver.is_empty() {
            continue;
        }
        // SAFETY: the borrowed event is valid while tracker lives; message input wakes network/capture commands.
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[runtime.tracker.change_event()]),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if result == WAIT_FAILED {
            return Err(windows::core::Error::from_thread().into());
        }
    }
    let connections: Vec<_> = runtime.clients.keys().copied().collect();
    for connection in connections {
        runtime.disconnect(connection);
    }
    InputController::recover_pending().context("final native input cleanup")?;
    Ok(())
}

impl Runtime {
    fn emit(&mut self, connection: u64, event: ServerEvent) {
        if let Some(client) = self.clients.get(&connection)
            && client.events.try_send(event).is_err()
        {
            let _ = client.cancellation.cancel();
            self.failed_clients.push(connection);
        }
    }
    fn broadcast(&mut self, event: ServerEvent) {
        for id in self.clients.keys().copied().collect::<Vec<_>>() {
            self.emit(id, event.clone());
        }
    }
    fn error(
        &mut self,
        connection: u64,
        request: Option<u64>,
        attachment: Option<u64>,
        code: ErrorCode,
        error: impl std::fmt::Display,
    ) {
        self.emit(
            connection,
            ServerEvent::Error {
                request_id: request,
                attachment,
                code,
                message: error.to_string(),
            },
        );
    }
    fn message(&mut self, message: Message) {
        match message {
            Message::Connect {
                peer,
                events,
                media,
                cancellation,
                result,
            } => match self.state.connect(peer) {
                Ok(connection) => {
                    self.clients.insert(
                        connection,
                        Client {
                            events,
                            media,
                            cancellation,
                        },
                    );
                    self.emit(
                        connection,
                        ServerEvent::Welcome {
                            version: anyremote_session::PROTOCOL_VERSION,
                            session_id: self.state.session_id(),
                            connection_id: connection,
                        },
                    );
                    let _ = result.send(connection);
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"connected","connection_id":connection})
                    );
                }
                Err(error) => eprintln!("connection rejected: {error:#}"),
            },
            Message::Control {
                connection,
                request,
            } => {
                if let Err(error) = self.control(connection, &request) {
                    self.error(
                        connection,
                        Some(request.id),
                        None,
                        control_error_code(&error),
                        error,
                    );
                }
            }
            Message::Input {
                connection,
                request,
            } => {
                if let Err(error) = self.input(connection, &request) {
                    self.error(
                        connection,
                        Some(request.id),
                        Some(request.attachment),
                        ErrorCode::InputRejected,
                        error,
                    );
                    // The error terminates this request. State is a separate push,
                    // so the client cannot consume a success before the rejection.
                    self.input_state(connection, request.attachment, 0, None);
                }
            }
            Message::Disconnect { connection } => self.disconnect(connection),
            Message::MediaSent {
                connection,
                attachment,
                delivered,
            } => {
                if let Some(active) = &mut self.active
                    && active.identity.connection_id == connection
                    && active.identity.id == attachment
                {
                    active.in_flight = false;
                    if !delivered {
                        active.force_keyframe = true;
                        active.dirty = true;
                    }
                }
            }
            Message::Stop => {}
        }
    }
    fn info(target: &TrackedWindow, snapshot: &WindowSnapshot) -> Result<WindowInfo> {
        Ok(WindowInfo {
            window_id: target.id().value(),
            title: native::title(target)?,
            process_id: snapshot.pid,
            geometry: geometry(snapshot, [snapshot.window.left, snapshot.window.top]),
            visible: snapshot.visible,
            enabled: snapshot.enabled,
            minimized: snapshot.minimized,
            foreground: snapshot.foreground,
        })
    }
    fn control(&mut self, connection: u64, request: &ControlRequest) -> Result<()> {
        request.validate()?;
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        match request.command {
            Command::ListWindows => {
                let windows = self
                    .targets
                    .values()
                    .filter_map(|target| {
                        target
                            .snapshot()
                            .ok()
                            .and_then(|s| Self::info(target, &s).ok())
                    })
                    .collect();
                self.emit(
                    connection,
                    ServerEvent::Windows {
                        request_id: request.id,
                        windows,
                    },
                );
            }
            Command::Status => self.emit(
                connection,
                ServerEvent::Status {
                    request_id: request.id,
                    status: self.state.snapshot(),
                },
            ),
            Command::Attach { window_id } => {
                ensure!(
                    self.active.is_none(),
                    "detach the current attachment before selecting another window"
                );
                if let LeaseState::Releasing { attachment } = self.state.snapshot().lease {
                    InputController::recover_pending()?;
                    self.state.confirm_released(attachment)?;
                }
                let target = self
                    .targets
                    .get(&window_id)
                    .context("unknown or retired window ID")?
                    .clone();
                let snapshot = target.snapshot()?;
                let window = Self::info(&target, &snapshot)?;
                let input = InputController::new(target.clone())?;
                let thread_id = self.thread_id;
                let capture = Capture::start_with_device(
                    self.device.clone(),
                    Target::Window(target.hwnd()),
                    CaptureOptions {
                        max_fps: 30,
                        ..Default::default()
                    },
                    move || native::wake_thread(thread_id, WAKE),
                )?;
                let identity = self.state.attach(connection, window_id)?;
                self.active = Some(Active {
                    identity: identity.clone(),
                    target,
                    capture,
                    input,
                    encoder: None,
                    generation: 1,
                    sequence_time: 0,
                    next_mapping: 1,
                    mappings: VecDeque::new(),
                    raw: None,
                    candidate: None,
                    dirty: false,
                    in_flight: false,
                    force_keyframe: true,
                    previous: snapshot,
                });
                self.emit(
                    connection,
                    ServerEvent::Attached {
                        request_id: request.id,
                        attachment: identity,
                        window,
                    },
                );
            }
            Command::Detach { attachment } => {
                self.state.attachment(connection, attachment)?;
                self.detach(connection, attachment, request.id)?;
            }
            Command::Activate { attachment } => {
                self.state.attachment(connection, attachment)?;
                let activation = native::activate(
                    &self
                        .active
                        .as_ref()
                        .context("attachment is no longer active")?
                        .target,
                    connection,
                    request.id,
                );
                if let Err(error) = &activation
                    && !matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::NotForeground)
                    )
                {
                    return activation;
                }
                let snapshot = self
                    .active
                    .as_ref()
                    .expect("activation retained attachment")
                    .target
                    .snapshot()?;
                let foreground = snapshot.foreground;
                // These events share the ordered control stream. A client must
                // know the resulting geometry before Active permits its reset
                // or NotForeground permits a real-click bootstrap. Even a
                // refused activation can invalidate the last presented mapping.
                self.apply_snapshot(snapshot)?;
                activation?;
                if !foreground {
                    return Err(anyremote_windows_control::Error::NotForeground.into());
                }
                self.emit(
                    connection,
                    ServerEvent::Active {
                        request_id: request.id,
                        attachment,
                    },
                );
            }
            Command::Resize { attachment, size } => {
                self.state.attachment(connection, attachment)?;
                self.release_view(0)?;
                native::resize(
                    &self
                        .active
                        .as_ref()
                        .context("attachment is no longer active")?
                        .target,
                    size,
                )?;
                self.emit(
                    connection,
                    ServerEvent::Resized {
                        request_id: request.id,
                        attachment,
                        size,
                    },
                );
            }
            Command::RequestKeyframe { attachment } => {
                self.state.attachment(connection, attachment)?;
                let active = self
                    .active
                    .as_mut()
                    .context("attachment is no longer active")?;
                active.force_keyframe = true;
                active.dirty = true;
                self.emit(
                    connection,
                    ServerEvent::KeyframeRequested {
                        request_id: request.id,
                        attachment,
                    },
                );
            }
        }
        Ok(())
    }
    fn release_view(&mut self, request_id: u64) -> Result<()> {
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        let attachment = active.identity.id;
        let connection = active.identity.connection_id;
        let held = matches!(self.state.snapshot().lease,LeaseState::Held{attachment:id}|LeaseState::Releasing{attachment:id} if id==attachment);
        if held {
            self.state.begin_release(attachment)?;
        }
        active.input.release_all()?;
        let state = keyboard_state(active.input.keyboard_state());
        if held {
            self.state.confirm_released(attachment)?;
        }
        self.emit(
            connection,
            ServerEvent::InputAck {
                request_id,
                attachment,
                sequence: None,
                state,
                buttons: Vec::new(),
            },
        );
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
        Ok(())
    }
    fn detach(&mut self, connection: u64, attachment: u64, request_id: u64) -> Result<()> {
        ensure!(
            self.active.as_ref().is_some_and(|active| {
                active.identity.id == attachment && active.identity.connection_id == connection
            }),
            "attachment is no longer active"
        );
        let release = self.state.detach(connection, attachment)?;
        let mut active = self.active.take().expect("attachment checked");
        let cleanup = active.input.release_all();
        drop(active);
        let outcome = cleanup.map_err(anyhow::Error::from).and_then(|()| {
            if release {
                self.state.confirm_released(attachment)?;
            }
            Ok(())
        });
        // Logical retirement is final even when native releases remain pending.
        // A failed request gets an asynchronous retirement plus its own error.
        self.emit(
            connection,
            ServerEvent::Detached {
                request_id: if outcome.is_ok() { request_id } else { 0 },
                attachment,
            },
        );
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
        outcome
    }
    fn disconnect(&mut self, connection: u64) {
        if let Some(client) = self.clients.remove(&connection) {
            let _ = client.cancellation.cancel();
        }
        let release = self.state.disconnect(connection);
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.identity.connection_id == connection)
        {
            let mut active = self.active.take().expect("active connection checked");
            let cleanup = active.input.release_all();
            drop(active);
            match cleanup {
                Ok(()) => {
                    if let Some(attachment) = release {
                        let _ = self.state.confirm_released(attachment);
                    }
                }
                Err(error) => eprintln!(
                    "{}",
                    serde_json::json!({"event":"cleanup_pending","connection_id":connection,"error":error.to_string()})
                ),
            }
        }
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
        eprintln!(
            "{}",
            serde_json::json!({"event":"disconnected","connection_id":connection,"lease":self.state.snapshot().lease})
        );
    }
    fn input(&mut self, connection: u64, request: &InputRequest) -> Result<()> {
        request.validate()?;
        self.state.attachment(connection, request.attachment)?;
        ensure!(
            self.active
                .as_ref()
                .is_some_and(|a| a.identity.id == request.attachment),
            "attachment is not active"
        );
        if matches!(request.command, InputCommand::Release) {
            self.release_view(request.id)?;
            return Ok(());
        }
        let resetting = matches!(&request.command,InputCommand::Keyboard {events,..} if matches!(events.as_slice(),[anyremote_session::KeyboardEvent::KeyboardReset {..}]))
            || matches!(request.command, InputCommand::BeginClick { .. });
        if resetting {
            self.state.claim_control(connection, request.attachment)?;
        } else {
            self.state.require_control(connection, request.attachment)?;
        }
        let active = self.active.as_mut().expect("attachment checked");
        let result = (|| -> Result<Option<u64>> {
            match &request.command {
                InputCommand::Keyboard { sequence, events } => {
                    let events = events
                        .iter()
                        .cloned()
                        .map(keyboard_event)
                        .collect::<Vec<_>>();
                    active.input.keyboard(*sequence, &events)?;
                    Ok(Some(*sequence))
                }
                InputCommand::BeginClick {
                    sequence,
                    epoch,
                    mapping_id,
                    point,
                    button,
                } => {
                    let (snapshot, point) = pointer(active, *mapping_id, *point, false)?;
                    active.input.begin_click(
                        *sequence,
                        *epoch,
                        &snapshot,
                        point,
                        native_button(*button),
                    )?;
                    Ok(Some(*sequence))
                }
                InputCommand::PointerMove {
                    epoch,
                    mapping_id,
                    point,
                } => {
                    let (snapshot, point) = pointer(active, *mapping_id, *point, false)?;
                    active.input.move_pointer(*epoch, &snapshot, point)?;
                    Ok(None)
                }
                InputCommand::Button {
                    epoch,
                    mapping_id,
                    point,
                    button,
                    down,
                } => {
                    let (snapshot, point) = pointer(active, *mapping_id, *point, !down)?;
                    active
                        .input
                        .button(*epoch, &snapshot, point, native_button(*button), *down)?;
                    Ok(None)
                }
                InputCommand::Wheel {
                    epoch,
                    mapping_id,
                    point,
                    delta,
                    horizontal,
                } => {
                    let (snapshot, point) = pointer(active, *mapping_id, *point, false)?;
                    active
                        .input
                        .wheel(*epoch, &snapshot, point, *delta, *horizontal)?;
                    Ok(None)
                }
                InputCommand::Release => unreachable!(),
            }
        })();
        if result.is_err() && !active.input.keyboard_state().synchronized {
            self.state.begin_release(request.attachment)?;
            if active.input.release_all().is_ok() {
                self.state.confirm_released(request.attachment)?;
            }
        }
        if let Ok(sequence) = result.as_ref() {
            self.input_state(connection, request.attachment, request.id, *sequence);
        }
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
        result.map(|_| ())
    }
    fn input_state(
        &mut self,
        connection: u64,
        attachment: u64,
        request_id: u64,
        sequence: Option<u64>,
    ) {
        let Some(active) = &self.active else {
            return;
        };
        if active.identity.connection_id != connection || active.identity.id != attachment {
            return;
        }
        let state = keyboard_state(active.input.keyboard_state());
        let buttons = [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::X1,
            Button::X2,
        ]
        .into_iter()
        .filter(|b| active.input.owns_button(native_button(*b)))
        .collect();
        self.emit(
            connection,
            ServerEvent::InputAck {
                request_id,
                attachment,
                sequence,
                state,
                buttons,
            },
        );
    }
    fn observe(&mut self) {
        let closed = self
            .targets
            .iter()
            .filter_map(|(&id, target)| target.validate().err().map(|_| id))
            .collect::<Vec<_>>();
        for window_id in closed {
            self.targets.remove(&window_id);
            if let Some(active) = &self.active
                && active.identity.window_id == window_id
            {
                let (c, a) = (active.identity.connection_id, active.identity.id);
                if let Err(error) = self.detach(c, a, 0) {
                    self.error(c, None, Some(a), ErrorCode::CleanupPending, error);
                }
            }
            self.broadcast(ServerEvent::WindowClosed { window_id });
        }
        let Some(active) = &self.active else {
            return;
        };
        let Ok(snapshot) = active.target.snapshot() else {
            return;
        };
        if snapshot.input_revision == active.previous.input_revision
            && snapshot.position_revision == active.previous.position_revision
            && snapshot.layout_matches(&active.previous)
            && snapshot.visible == active.previous.visible
            && snapshot.enabled == active.previous.enabled
            && snapshot.minimized == active.previous.minimized
            && snapshot.foreground == active.previous.foreground
        {
            return;
        }
        let _ = self.apply_snapshot(snapshot);
    }
    fn apply_snapshot(&mut self, snapshot: WindowSnapshot) -> Result<()> {
        let active = self
            .active
            .as_ref()
            .context("attachment is no longer active")?;
        let window = Self::info(&active.target, &snapshot)?;
        let focus_lost = active.previous.foreground && !snapshot.foreground;
        if focus_lost && let Err(error) = self.release_view(0) {
            eprintln!("focus-loss cleanup: {error:#}");
        }
        let active = self.active.as_mut().expect("observe retained attachment");
        if let Some(raw) = &mut active.raw
            && raw.snapshot.layout_matches(&snapshot)
            && let Ok(origin) = native::capture_origin(&snapshot, raw.image.size())
        {
            raw.snapshot = snapshot.clone();
            raw.origin = origin;
            active.dirty = true;
        }
        active.previous = snapshot;
        self.broadcast(ServerEvent::WindowChanged { window });
        Ok(())
    }
    fn video(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        let connection = active.identity.connection_id;
        let attachment = active.identity.id;
        let result = (|| -> Result<Option<(ServerEvent, VideoFrame)>> {
            let before = active.target.snapshot()?;
            if let Some(frame) = active.capture.try_frame()? {
                if self.diagnostics {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "event":"capture_arrived", "attachment":attachment,
                            "capture_timestamp_100ns":frame.timestamp_100ns(), "size":frame.size(),
                        })
                    );
                }
                // Keep the newest owned pixels before any fallible observation.
                // A static source may never produce another frame after a
                // transient StateChanged. The candidate is bounded to one image.
                active.candidate = Some(CandidateFrame {
                    frame,
                    snapshot: before,
                });
            }
            if let Some(candidate) = &active.candidate {
                let after = active.target.snapshot()?;
                let same_layout = candidate.snapshot.layout_matches(&after);
                let origin = native::capture_origin(&after, candidate.frame.size());
                if self.diagnostics {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "event":"capture_binding", "attachment":attachment,
                            "capture_timestamp_100ns":candidate.frame.timestamp_100ns(),
                            "accepted":same_layout && origin.is_ok(), "same_layout":same_layout,
                            "input_before":candidate.snapshot.input_revision, "input_after":after.input_revision,
                            "origin_error":origin.as_ref().err().map(ToString::to_string),
                        })
                    );
                }
                if same_layout && let Ok(origin) = origin {
                    // Like the existing cached-frame re-presentation, position
                    // and focus may be rebound only within the same layout.
                    // Acquisition time remains the time of these actual pixels.
                    let candidate = active.candidate.take().expect("candidate checked");
                    active.raw = Some(RawFrame {
                        captured: candidate.frame.timestamp_100ns(),
                        image: candidate.frame.into_image(),
                        snapshot: after,
                        origin,
                    });
                    active.dirty = true;
                } else if !same_layout {
                    // A resize/DPI/nonclient layout transition requires pixels
                    // acquired for that new layout, rather than relabeling this one.
                    active.candidate = None;
                }
            }
            if active.in_flight || !active.dirty {
                return Ok(None);
            }
            let Some(raw) = &active.raw else {
                return Ok(None);
            };
            let current = active.target.snapshot()?;
            if !raw.snapshot.layout_matches(&current)
                || raw.snapshot.input_revision != current.input_revision
            {
                return Ok(None);
            }
            let size = raw.image.size();
            let encoder_options = EncoderOptions {
                backend: if self.software {
                    EncoderBackend::Software
                } else {
                    EncoderBackend::Hardware
                },
                frame_rate: [30, 1],
                bitrate: 8_000_000,
                ..Default::default()
            };
            if active
                .encoder
                .as_ref()
                .is_some_and(|e| e.description().size != size)
            {
                active.generation = active
                    .generation
                    .checked_add(1)
                    .context("video generation exhausted")?;
                active.encoder = None;
            }
            if active.encoder.is_none() {
                active.encoder = Some(Encoder::new(
                    self.device.clone(),
                    StreamDescription {
                        stream_id: attachment,
                        generation: active.generation,
                        size,
                    },
                    encoder_options,
                )?);
            }
            let encoder = active.encoder.as_mut().expect("encoder initialized");
            if active.force_keyframe {
                encoder.request_keyframe();
            }
            let timestamp = raw.captured.max(
                active
                    .sequence_time
                    .checked_add(1)
                    .context("video time exhausted")?,
            );
            let client = self
                .clients
                .get(&connection)
                .context("video connection retired")?;
            let packet = encoder.encode(
                &raw.image,
                FrameTiming {
                    timestamp_100ns: timestamp,
                    duration_100ns: 333_334,
                },
                Wait {
                    deadline: Instant::now() + Duration::from_secs(3),
                    cancellation: &client.cancellation,
                },
            )?;
            let mapping_id = active.next_mapping;
            active.next_mapping = active
                .next_mapping
                .checked_add(1)
                .context("mapping identity exhausted")?;
            let geometry = geometry(&raw.snapshot, raw.origin);
            active.mappings.push_back(Mapping {
                id: mapping_id,
                snapshot: raw.snapshot.clone(),
                origin: raw.origin,
            });
            while active.mappings.len() > MAP_HISTORY {
                active.mappings.pop_front();
            }
            let frame = VideoFrame {
                header: VideoHeader {
                    attachment,
                    window_id: active.identity.window_id,
                    mapping_id,
                    geometry: geometry.clone(),
                    stream_id: attachment,
                    generation: active.generation,
                    sequence: packet.sequence(),
                    size,
                    frame_rate: packet.frame_rate(),
                    timestamp_100ns: timestamp,
                    duration_100ns: packet.timing().duration_100ns,
                    capture_timestamp_100ns: raw.captured,
                    keyframe: packet.is_keyframe(),
                },
                h264: packet.data().to_vec(),
                alpha: match packet.alpha() {
                    AlphaPlane::Opaque => None,
                    AlphaPlane::Full(bytes) => Some(bytes.clone()),
                },
            };
            active.sequence_time = timestamp;
            active.dirty = false;
            active.force_keyframe = false;
            active.in_flight = true;
            Ok(Some((
                ServerEvent::Mapping {
                    attachment,
                    mapping_id,
                    geometry,
                    size,
                },
                frame,
            )))
        })();
        match result {
            Ok(Some((mapping, frame))) => {
                self.emit(connection, mapping);
                if let Some(client) = self.clients.get(&connection)
                    && client.media.try_send(frame).is_err()
                {
                    let _ = client.cancellation.cancel();
                    self.failed_clients.push(connection);
                }
            }
            Ok(None) => {}
            Err(error) => {
                if error
                    .downcast_ref::<anyremote_windows_control::Error>()
                    .is_some_and(|e| matches!(e, anyremote_windows_control::Error::StateChanged))
                {
                    return;
                }
                self.error(connection, None, Some(attachment), ErrorCode::Codec, &error);
                // A processing failure retires the attachment instead of sending an uncertain reference chain.
                if let Err(error) = self.detach(connection, attachment, 0) {
                    self.error(
                        connection,
                        None,
                        Some(attachment),
                        ErrorCode::CleanupPending,
                        error,
                    );
                }
            }
        }
    }
}

fn control_error_code(error: &anyhow::Error) -> ErrorCode {
    use anyremote_windows_control::Error;
    match error.downcast_ref::<Error>() {
        Some(Error::NotForeground) => ErrorCode::NotForeground,
        Some(Error::StaleTarget | Error::Closed) => ErrorCode::SourceClosed,
        Some(Error::StateChanged | Error::StaleGeometry) => ErrorCode::StaleGeometry,
        Some(_) => ErrorCode::Platform,
        None if error.downcast_ref::<windows::core::Error>().is_some() => ErrorCode::Platform,
        None => ErrorCode::InvalidRequest,
    }
}

fn geometry(snapshot: &WindowSnapshot, origin: [i32; 2]) -> Geometry {
    Geometry {
        position_revision: snapshot.position_revision,
        layout_revision: snapshot.layout_revision,
        input_revision: snapshot.input_revision,
        window: [
            snapshot.window.left,
            snapshot.window.top,
            snapshot.window.right,
            snapshot.window.bottom,
        ],
        client: [
            snapshot.client.left,
            snapshot.client.top,
            snapshot.client.right,
            snapshot.client.bottom,
        ],
        capture_origin: origin,
    }
}
fn pointer(
    active: &Active,
    mapping_id: u64,
    point: [i32; 2],
    release: bool,
) -> Result<(WindowSnapshot, ClientPoint)> {
    if release {
        return Ok((active.previous.clone(), ClientPoint { x: 0, y: 0 }));
    }
    let mapping = active
        .mappings
        .iter()
        .find(|m| m.id == mapping_id)
        .context("mapping is retired or was never presented")?;
    Ok((
        mapping.snapshot.clone(),
        translate_point(
            point,
            mapping.origin,
            [mapping.snapshot.client.left, mapping.snapshot.client.top],
        )?,
    ))
}
fn translate_point(
    point: [i32; 2],
    capture_origin: [i32; 2],
    client_origin: [i32; 2],
) -> Result<ClientPoint> {
    let offset = |axis: usize| {
        i32::try_from(
            i64::from(point[axis]) + i64::from(capture_origin[axis])
                - i64::from(client_origin[axis]),
        )
    };
    Ok(ClientPoint {
        x: offset(0)?,
        y: offset(1)?,
    })
}
fn native_button(button: Button) -> anyremote_input::Button {
    button.into()
}
fn keyboard_event(event: anyremote_session::KeyboardEvent) -> anyremote_input::KeyboardEvent {
    event.into()
}
fn keyboard_state(state: anyremote_input::KeyboardState) -> KeyboardState {
    state.into()
}

#[cfg(test)]
mod tests {
    use super::{control_error_code, translate_point};
    use anyremote_session::ErrorCode;

    #[test]
    fn frame_points_account_for_nonclient_insets_and_negative_monitor_coordinates() {
        let point = translate_point([40, 60], [-1912, -480], [-1908, -448]).unwrap();
        assert_eq!((point.x, point.y), (36, 28));
        let drag = translate_point([-10, -20], [-1912, -480], [-1908, -448]).unwrap();
        assert_eq!((drag.x, drag.y), (-14, -52));
    }

    #[test]
    fn forged_coordinates_cannot_wrap_into_the_client_area() {
        assert!(translate_point([i32::MAX, 0], [i32::MAX, 0], [i32::MIN, 0]).is_err());
        assert!(translate_point([0, i32::MIN], [0, i32::MIN], [0, i32::MAX]).is_err());
    }

    #[test]
    fn activation_fallback_requires_an_explicit_foreground_error() {
        use anyremote_windows_control::Error;
        let denied = anyhow::Error::from(Error::NotForeground).context("activate target");
        assert_eq!(control_error_code(&denied), ErrorCode::NotForeground);
        assert_eq!(
            control_error_code(&Error::StaleTarget.into()),
            ErrorCode::SourceClosed
        );
        assert_eq!(
            control_error_code(&Error::StateChanged.into()),
            ErrorCode::StaleGeometry
        );
        assert_eq!(
            control_error_code(&Error::WrongDesktop.into()),
            ErrorCode::Platform
        );
        assert_eq!(
            control_error_code(&anyhow::anyhow!("invalid attachment")),
            ErrorCode::InvalidRequest
        );
    }
}
