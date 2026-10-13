use crate::{
    attachment::ActiveAttachment,
    encoder_worker::EncoderWorker,
    fixture::Fixture,
    native,
    window_stream::{WindowStream, geometry},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    ActivationOutcome, CleanupResult, Command, ControlRequest, ErrorCode, Failure, InputCommand,
    InputOutcome, InputRequest, LeaseState, RetirementReason, ServerEvent, SessionState,
    WindowInfo, media::VideoFrame,
};
use anyremote_windows_control::{InputController, TrackedWindow, WindowSnapshot, WindowTracker};
use anyremote_windows_graphics::{Device, DevicePolicy};
use anyremote_windows_video::Cancellation;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};
use windows::Win32::{
    Foundation::{HWND, WAIT_FAILED},
    System::Threading::{GetCurrentThreadId, INFINITE},
    UI::WindowsAndMessaging::*,
};

const WAKE: u32 = WM_APP + 41;

pub(crate) enum Outbound {
    Control(ServerEvent),
    Input(ServerEvent),
}
pub(crate) enum Message {
    Connect {
        peer: String,
        events: mpsc::Sender<Outbound>,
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
    events: mpsc::Sender<Outbound>,
    media: mpsc::Sender<VideoFrame>,
    cancellation: Cancellation,
}
struct Runtime {
    tracker: WindowTracker,
    targets: HashMap<u64, TrackedWindow>,
    clients: HashMap<u64, Client>,
    state: SessionState,
    active: Option<ActiveAttachment>,
    device: Arc<Device>,
    worker: EncoderWorker,
    worker_error: Option<Failure>,
    diagnostics: bool,
    thread_id: u32,
    failed_clients: Vec<u64>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.diagnostics {
            native::trace("runtime_drop_begin", None);
        }
        for client in self.clients.values() {
            let _ = client.cancellation.cancel();
        }
        if let Some(active) = self.active.take() {
            match active.retire(&mut self.state) {
                Ok(CleanupResult::Complete) => {}
                Ok(CleanupResult::Pending { error }) => {
                    eprintln!(
                        "native cleanup pending during attachment teardown: {}",
                        error.message
                    );
                }
                Err(error) => eprintln!("attachment teardown: {error:#}"),
            }
        }
        // Native input is released above before joining the encoder. Driver calls
        // are not forcibly interrupted by their cooperative timeout.
        if self.diagnostics {
            native::trace("encoder_shutdown_begin", None);
        }
        if let Err(error) = self.worker.shutdown() {
            eprintln!("encoder teardown: {error:#}");
        }
        if self.diagnostics {
            native::trace("encoder_shutdown_end", None);
            native::trace("runtime_drop_end", None);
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
            device: device.clone(),
            worker: EncoderWorker::new(
                device.clone(),
                settings.software,
                thread_id,
                WAKE,
                settings.fixture,
            )?,
            worker_error: None,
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
    if runtime.diagnostics {
        native::trace("native_loop_stopped", None);
    }
    let connections: Vec<_> = runtime.clients.keys().copied().collect();
    for connection in connections {
        runtime.disconnect(connection);
    }
    InputController::recover_pending().context("final native input cleanup")?;
    Ok(())
}

impl Runtime {
    fn emit(&mut self, connection: u64, event: Outbound) {
        if let Some(client) = self.clients.get(&connection)
            && client.events.try_send(event).is_err()
        {
            let _ = client.cancellation.cancel();
            self.failed_clients.push(connection);
        }
    }
    fn control_event(&mut self, connection: u64, event: ServerEvent) {
        self.emit(connection, Outbound::Control(event));
    }
    fn input_event(&mut self, connection: u64, event: ServerEvent) {
        self.emit(connection, Outbound::Input(event));
    }
    fn broadcast(&mut self, event: ServerEvent) {
        for connection in self.clients.keys().copied().collect::<Vec<_>>() {
            self.control_event(connection, event.clone());
        }
    }
    fn lease_changed(&mut self) {
        self.broadcast(ServerEvent::Lease {
            lease: self.state.snapshot().lease,
        });
    }
    fn failure(code: ErrorCode, error: impl std::fmt::Display) -> Failure {
        Failure {
            code,
            message: error.to_string(),
        }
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
                    self.control_event(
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
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(control_error_code(&error), error),
                        },
                    );
                }
            }
            Message::Input {
                connection,
                request,
            } => self.input(connection, &request),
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
                    active.stream.sent(delivered);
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
                self.control_event(
                    connection,
                    ServerEvent::Windows {
                        request_id: request.id,
                        windows,
                    },
                );
            }
            Command::Status => self.control_event(
                connection,
                ServerEvent::Status {
                    request_id: request.id,
                    status: self.state.snapshot(),
                },
            ),
            Command::Attach { window_id } => {
                ensure!(
                    self.worker_error.is_none(),
                    "encoder worker is unavailable; restart the host"
                );
                ensure!(
                    self.active.is_none(),
                    "detach the current attachment before selecting another window"
                );
                if let LeaseState::Releasing { attachment } = self.state.snapshot().lease {
                    InputController::recover_pending()?;
                    self.state.confirm_released(attachment)?;
                    self.lease_changed();
                }
                let target = self
                    .targets
                    .get(&window_id)
                    .context("unknown or retired window ID")?
                    .clone();
                let snapshot = target.snapshot()?;
                let window = Self::info(&target, &snapshot)?;
                let input = InputController::new(target.clone())?;
                let identity = self.state.attach(connection, window_id)?;
                let stream = match WindowStream::new(
                    identity.clone(),
                    &target,
                    self.device.clone(),
                    self.thread_id,
                    WAKE,
                    self.diagnostics,
                ) {
                    Ok(stream) => stream,
                    Err(error) => {
                        self.state.detach(connection, identity.id)?;
                        return Err(error);
                    }
                };
                self.active = Some(ActiveAttachment {
                    identity: identity.clone(),
                    target,
                    input,
                    stream,
                    previous: snapshot,
                });
                self.control_event(
                    connection,
                    ServerEvent::Attached {
                        request_id: request.id,
                        attachment: identity,
                        window,
                    },
                );
            }
            Command::Detach { attachment } => {
                let cleanup = self.retire(connection, attachment)?;
                self.control_event(
                    connection,
                    ServerEvent::Detached {
                        request_id: request.id,
                        attachment,
                        cleanup,
                    },
                );
                self.lease_changed();
            }
            Command::Activate { attachment } => {
                self.state.attachment(connection, attachment)?;
                let active = self
                    .active
                    .as_ref()
                    .context("attachment is no longer active")?;
                let activation = native::activate(&active.target, connection, request.id.get());
                if let Err(error) = &activation
                    && !matches!(
                        error.downcast_ref::<anyremote_windows_control::Error>(),
                        Some(anyremote_windows_control::Error::NotForeground)
                    )
                {
                    return activation;
                }
                let snapshot = active.target.snapshot()?;
                let window = Self::info(&active.target, &snapshot)?;
                let outcome = if snapshot.foreground {
                    ActivationOutcome::Foreground
                } else {
                    ActivationOutcome::NotForeground
                };
                self.apply_snapshot(snapshot)?;
                self.control_event(
                    connection,
                    ServerEvent::Activation {
                        request_id: request.id,
                        attachment,
                        outcome,
                        window,
                    },
                );
            }
            Command::Resize { attachment, size } => {
                self.state.attachment(connection, attachment)?;
                let cleanup = self.release_view();
                ensure!(
                    matches!(cleanup, CleanupResult::Complete),
                    "native input cleanup remains pending: {cleanup:?}"
                );
                native::resize(
                    &self
                        .active
                        .as_ref()
                        .context("attachment is no longer active")?
                        .target,
                    size,
                )?;
                self.control_event(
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
                self.active
                    .as_mut()
                    .context("attachment is no longer active")?
                    .stream
                    .request_keyframe();
                self.control_event(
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

    /// All non-retiring cleanup (focus loss, resize and explicit release) uses
    /// the same lease transition and publishes its actual post-cleanup state.
    fn release_view(&mut self) -> CleanupResult {
        let Some(active) = &mut self.active else {
            return CleanupResult::Complete;
        };
        let attachment = active.identity.id;
        let connection = active.identity.connection_id;
        let cleanup = active.release(&mut self.state);
        let state = active.input_snapshot();
        self.input_event(
            connection,
            ServerEvent::InputState {
                attachment,
                state,
                cleanup: Some(cleanup.clone()),
            },
        );
        self.lease_changed();
        cleanup
    }

    fn retire(&mut self, connection: u64, attachment: u64) -> Result<CleanupResult> {
        self.state.attachment(connection, attachment)?;
        ensure!(
            self.active.as_ref().is_some_and(
                |a| a.identity.id == attachment && a.identity.connection_id == connection
            ),
            "attachment is no longer active"
        );
        let result = self
            .active
            .take()
            .expect("attachment checked")
            .retire(&mut self.state);
        if self.diagnostics {
            native::trace("attachment_drop_end", Some(attachment));
        }
        result
    }

    fn retire_unsolicited(&mut self, reason: RetirementReason) {
        let Some(active) = &self.active else {
            return;
        };
        let (connection, attachment) = (active.identity.connection_id, active.identity.id);
        match self.retire(connection, attachment) {
            Ok(cleanup) => self.control_event(
                connection,
                ServerEvent::AttachmentRetired {
                    attachment,
                    reason,
                    cleanup,
                },
            ),
            Err(error) => self.control_event(
                connection,
                ServerEvent::Fault {
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::Platform, error),
                },
            ),
        }
        self.lease_changed();
    }

    fn disconnect(&mut self, connection: u64) {
        if let Some(client) = self.clients.remove(&connection) {
            let _ = client.cancellation.cancel();
        }
        if let Some(active) = &self.active
            && active.identity.connection_id == connection
        {
            let attachment = active.identity.id;
            match self.retire(connection, attachment) {
                Ok(CleanupResult::Complete) => {}
                cleanup => eprintln!(
                    "{}",
                    serde_json::json!({"event":"cleanup_pending","connection_id":connection,"result":format!("{cleanup:?}")})
                ),
            }
        }
        self.state.disconnect(connection);
        self.lease_changed();
        eprintln!(
            "{}",
            serde_json::json!({"event":"disconnected","connection_id":connection,"lease":self.state.snapshot().lease})
        );
    }

    fn input(&mut self, connection: u64, request: &InputRequest) {
        let mut cleanup = None;
        let result = (|| -> Result<Option<u64>> {
            request.validate()?;
            self.state.attachment(connection, request.attachment)?;
            ensure!(
                self.active
                    .as_ref()
                    .is_some_and(|a| a.identity.id == request.attachment
                        && a.identity.connection_id == connection),
                "attachment is not active"
            );
            if matches!(request.command, InputCommand::Release) {
                let outcome = self
                    .active
                    .as_mut()
                    .expect("attachment checked")
                    .release(&mut self.state);
                let complete = matches!(outcome, CleanupResult::Complete);
                cleanup = Some(outcome);
                ensure!(complete, "native input cleanup remains pending");
                return Ok(None);
            }
            let resetting = matches!(&request.command, InputCommand::Keyboard { events, .. } if matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyboardReset { .. }]))
                || matches!(request.command, InputCommand::BeginClick { .. });
            if resetting {
                self.state.claim_control(connection, request.attachment)?;
            } else {
                self.state.require_control(connection, request.attachment)?;
            }
            let active = self.active.as_mut().expect("attachment checked");
            match &request.command {
                InputCommand::Keyboard { sequence, events } => {
                    let events = events.iter().cloned().map(Into::into).collect::<Vec<_>>();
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
                    let (snapshot, point) = active.pointer(*mapping_id, *point, false)?;
                    active.input.begin_click(
                        *sequence,
                        *epoch,
                        &snapshot,
                        point,
                        (*button).into(),
                    )?;
                    Ok(Some(*sequence))
                }
                InputCommand::PointerMove {
                    epoch,
                    mapping_id,
                    point,
                } => {
                    let (snapshot, point) = active.pointer(*mapping_id, *point, false)?;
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
                    let (snapshot, point) = active.pointer(*mapping_id, *point, !down)?;
                    active
                        .input
                        .button(*epoch, &snapshot, point, (*button).into(), *down)?;
                    Ok(None)
                }
                InputCommand::Wheel {
                    epoch,
                    mapping_id,
                    point,
                    delta,
                    horizontal,
                } => {
                    let (snapshot, point) = active.pointer(*mapping_id, *point, false)?;
                    active
                        .input
                        .wheel(*epoch, &snapshot, point, *delta, *horizontal)?;
                    Ok(None)
                }
                InputCommand::Release => unreachable!(),
            }
        })();
        let active = self.active.as_mut().filter(|a| {
            a.identity.id == request.attachment && a.identity.connection_id == connection
        });
        let state = active.map(|active| {
            if result.is_err() && cleanup.is_none() && !active.input.keyboard_state().synchronized {
                cleanup = Some(active.release(&mut self.state));
            }
            active.input_snapshot()
        });
        let (sequence, outcome) = match result {
            Ok(sequence) => (sequence, InputOutcome::Accepted),
            Err(error) => (
                None,
                InputOutcome::Rejected {
                    error: Self::failure(ErrorCode::InputRejected, error),
                },
            ),
        };
        self.input_event(
            connection,
            ServerEvent::InputResult {
                request_id: request.id,
                attachment: request.attachment,
                sequence,
                outcome,
                state,
                cleanup,
            },
        );
        self.lease_changed();
    }

    fn observe(&mut self) {
        let closed = self
            .targets
            .iter()
            .filter_map(|(&id, target)| target.validate().err().map(|_| id))
            .collect::<Vec<_>>();
        for window_id in closed {
            self.targets.remove(&window_id);
            if self
                .active
                .as_ref()
                .is_some_and(|a| a.identity.window_id == window_id)
            {
                self.retire_unsolicited(RetirementReason::SourceClosed);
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
        if let Err(error) = self.apply_snapshot(snapshot) {
            eprintln!("window observation: {error:#}");
        }
    }

    fn apply_snapshot(&mut self, snapshot: WindowSnapshot) -> Result<()> {
        let active = self
            .active
            .as_ref()
            .context("attachment is no longer active")?;
        let window = Self::info(&active.target, &snapshot)?;
        if active.previous.foreground && !snapshot.foreground {
            self.release_view();
        }
        let active = self.active.as_mut().expect("observe retained attachment");
        active.stream.observe(&snapshot);
        active.previous = snapshot;
        self.broadcast(ServerEvent::WindowChanged { window });
        Ok(())
    }

    fn video(&mut self) {
        if self.worker_error.is_some() {
            return;
        }
        let completed = match self
            .worker
            .take(self.active.as_ref().map(|active| active.identity.id))
        {
            Ok(completed) => completed,
            Err(error) => {
                let error = Self::failure(ErrorCode::Codec, error);
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"encoder_failed","error":error})
                );
                self.worker_error = Some(error.clone());
                self.broadcast(ServerEvent::Fault {
                    attachment: None,
                    error: error.clone(),
                });
                self.retire_unsolicited(RetirementReason::Failure(error));
                return;
            }
        };
        let result = (|| -> Result<Option<(u64, ServerEvent, VideoFrame)>> {
            let Some(active) = &mut self.active else {
                return Ok(None);
            };
            if let Some(output) = completed
                .map(|completion| active.stream.complete(&active.target, completion))
                .transpose()?
                .flatten()
            {
                // Publish a completed frame before any further fallible capture
                // observation, otherwise a transient snapshot could lose it while
                // leaving the stream waiting forever for its send completion.
                return Ok(Some((active.identity.connection_id, output.0, output.1)));
            }
            active.stream.poll(&active.target, &self.worker)?;
            Ok(None)
        })();
        match result {
            Ok(Some((connection, mapping, frame))) => {
                self.control_event(connection, mapping);
                if let Some(client) = self.clients.get(&connection)
                    && client.media.try_send(frame).is_err()
                {
                    let _ = client.cancellation.cancel();
                    self.failed_clients.push(connection);
                }
            }
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<anyremote_windows_control::Error>(),
                    Some(anyremote_windows_control::Error::StateChanged)
                ) => {}
            Err(error) => self.retire_unsolicited(RetirementReason::Failure(Self::failure(
                ErrorCode::Codec,
                error,
            ))),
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
