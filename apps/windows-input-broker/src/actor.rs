//! The helper's sole native input owner. IPC never runs on this thread.
use crate::{
    broker_peer::{self, Peer},
    broker_protocol::*,
    broker_transport::Event,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_input::ReceiveFailure;
use anyremote_windows_control::{
    ControlError, ControlFailure, DesktopInputController, DisplaySnapshot, DisplayTracker,
    Error as ControlNativeError, ScreenPoint, WindowTracker,
};
use anyremote_windows_session::{
    ConnectionState, LockState, Session, SessionChange, SessionObserver, SessionSnapshot,
};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_FAILED, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, WM_QUIT,
    },
};

const OUTPUT_CAPACITY: usize = 32;
const RETRY_INTERVAL: Duration = Duration::from_millis(10);
const RETRY_BUDGET: Duration = Duration::from_secs(1);

/// These facts have already been checked against retained native peers by main.
pub struct ActorConfig {
    pub hello: HostHello,
    pub hello_ack: HelloAck,
    pub host: Arc<Peer>,
    pub revoke: Event,
}

pub struct ActorHandle {
    pub sender: ActorSender,
    pub notices: tokio::sync::mpsc::Receiver<HelperFrame>,
    pub thread: JoinHandle<Result<()>>,
}

#[derive(Default)]
struct Mailbox {
    operation: Option<(u64, Mutation)>,
    busy: bool,
    next_op: u64,
    revoke_binding: Option<u64>,
    revoked: bool,
    shutdown: bool,
    senders: usize,
}

struct Shared {
    state: Mutex<Mailbox>,
    event: OwnedHandle,
}

impl Shared {
    fn handle(&self) -> HANDLE {
        HANDLE(self.event.as_raw_handle())
    }

    fn wake(&self) {
        // SAFETY: Every caller retains this owned event through the shared Arc.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

/// Bounded ingress plus monotonic out-of-band revocation. Dropping the last
/// sender revokes the run, even if the pipe reader failed before decoding EOF.
pub struct ActorSender(Arc<Shared>);

impl Clone for ActorSender {
    fn clone(&self) -> Self {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .senders += 1;
        Self(self.0.clone())
    }
}

impl Drop for ActorSender {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.senders -= 1;
        if state.senders == 0 {
            state.revoked = true;
            self.0.wake();
        }
    }
}

impl ActorSender {
    pub fn send(&self, frame: HostFrame) -> Result<()> {
        if let Err(error) = frame.validate() {
            self.revoke();
            return Err(error);
        }
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let result = state.receive(frame);
        if result.is_err() {
            state.revoked = true;
        }
        self.0.wake();
        result
    }

    pub fn revoke(&self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .revoked = true;
        self.0.wake();
    }
}

impl Mailbox {
    fn receive(&mut self, frame: HostFrame) -> Result<()> {
        match frame {
            HostFrame::Hello(_) => bail!("second broker handshake"),
            HostFrame::Operation { op_id, command } => {
                ensure!(!self.revoked && !self.shutdown, "broker run was revoked");
                ensure!(
                    !self.busy && self.operation.is_none(),
                    "broker operation already in flight"
                );
                ensure!(op_id == self.next_op, "broker operation sequence mismatch");
                self.next_op = op_id
                    .checked_add(1)
                    .context("broker operation sequence exhausted")?;
                self.busy = true;
                self.operation = Some((op_id, command));
            }
            HostFrame::Revoke {
                scope: RevokeScope::Run {},
                ..
            } => self.revoked = true,
            HostFrame::Revoke {
                scope: RevokeScope::Binding { binding_id },
                ..
            } => {
                self.revoke_binding = Some(
                    self.revoke_binding
                        .map_or(binding_id, |old| old.max(binding_id)),
                );
            }
            HostFrame::Shutdown {} => {
                self.revoked = true;
                self.shutdown = true;
            }
        }
        Ok(())
    }
}

pub fn spawn(config: ActorConfig) -> Result<ActorHandle> {
    config.hello.validate()?;
    // SAFETY: Unnamed auto-reset event, not inherited by any other process.
    let event = unsafe { CreateEventW(None, false, false, None) }?;
    let shared = Arc::new(Shared {
        state: Mutex::new(Mailbox {
            next_op: 1,
            senders: 1,
            ..Default::default()
        }),
        // SAFETY: CreateEventW transferred this non-pseudo owned handle.
        event: unsafe { OwnedHandle::from_raw_handle(event.0) },
    });
    let (output, notices) = tokio::sync::mpsc::channel(OUTPUT_CAPACITY);
    let (ready, initialized) = mpsc::sync_channel(1);
    let worker = shared.clone();
    let thread = thread::Builder::new()
        .name("anyremote-high-input".into())
        .spawn(move || {
            let actor = Actor::new(config, worker, output);
            match actor {
                Ok(mut actor) => {
                    let _ = ready.send(Ok(()));
                    actor.run()
                }
                Err(error) => {
                    let _ = ready.send(Err(format!("{error:#}")));
                    Err(error)
                }
            }
        })?;
    match initialized.recv() {
        Ok(Ok(())) => Ok(ActorHandle {
            sender: ActorSender(shared),
            notices,
            thread,
        }),
        failure => {
            // No controller exists before successful startup. Join before the
            // caller closes diagnostics or exits the helper process.
            let joined = thread.join();
            match failure {
                Ok(Err(message)) => bail!("initialize broker actor: {message}; thread: {joined:?}"),
                _ => bail!("broker actor readiness ended; thread: {joined:?}"),
            }
        }
    }
}

struct Recovery {
    started: Instant,
    next: Option<Instant>,
    observed: u64,
}

impl Recovery {
    fn new(now: Instant, observed: u64) -> Self {
        Self {
            started: now,
            next: Some(now + RETRY_INTERVAL),
            observed,
        }
    }
    fn due(&mut self, now: Instant, observed: u64, pumped: bool) -> bool {
        let changed = self.observed != observed;
        self.observed = observed;
        changed || pumped || self.next.is_some_and(|next| now >= next)
    }
    fn pending(&mut self, now: Instant) {
        let deadline = self.started + RETRY_BUDGET;
        self.next = (now < deadline).then(|| (now + RETRY_INTERVAL).min(deadline));
    }
}

struct Binding {
    status: BindingStatus,
    snapshot: DisplaySnapshot,
    controller: Option<DesktopInputController>,
    recovery: Option<Recovery>,
}

impl Binding {
    fn snapshot(&self) -> BindingStatus {
        let mut status = self.status.clone();
        if let Some(controller) = &self.controller {
            status.input = input_state(controller);
        }
        status
    }

    fn start_release(&mut self, retire: bool, observed: u64) {
        if self.status.phase == BindingPhase::Retired {
            return;
        }
        if retire {
            self.status.phase = BindingPhase::Retiring;
        } else if self.status.phase != BindingPhase::Retiring {
            self.status.phase = BindingPhase::Releasing;
        }
        if self.recovery.is_none() {
            self.recovery = Some(Recovery::new(Instant::now(), observed));
            self.release();
        }
    }

    fn release(&mut self) {
        let Some(controller) = &mut self.controller else {
            return;
        };
        match controller.release_all() {
            Ok(()) => {
                self.status.input = input_state(controller);
                self.status.cleanup = Some(Cleanup::Complete {});
                self.recovery = None;
                if self.status.phase == BindingPhase::Retiring {
                    // Keep callbacks and the controller alive until the public
                    // cleanup operation itself confirms completion.
                    self.controller = None;
                    self.status.phase = BindingPhase::Retired;
                } else {
                    self.status.phase = BindingPhase::Bound;
                }
            }
            Err(error) => {
                self.status.cleanup = Some(Cleanup::Pending {
                    error: Failure::new(FailureKind::CleanupPending, error.to_string()),
                });
                self.recovery
                    .as_mut()
                    .expect("release scheduled")
                    .pending(Instant::now());
            }
        }
    }
}

struct Actor {
    config: ActorConfig,
    shared: Arc<Shared>,
    output: Option<tokio::sync::mpsc::Sender<HelperFrame>>,
    notice_seq: u64,
    last_status: Option<Status>,
    windows: WindowTracker,
    displays: DisplayTracker,
    session: SessionObserver,
    session_baseline: SessionSnapshot,
    session_observing: bool,
    run_phase: RunPhase,
    next_binding: u64,
    last_attempt: u64,
    binding: Option<Binding>,
}

impl Actor {
    fn new(
        config: ActorConfig,
        shared: Arc<Shared>,
        output: tokio::sync::mpsc::Sender<HelperFrame>,
    ) -> Result<Self> {
        ensure!(
            config.host.is_alive()?,
            "host exited before broker initialization"
        );
        broker_peer::ensure_default_desktop()?;
        let current = Session::current()?;
        let session = current.observe()?;
        let baseline = session.current()?;
        ensure!(
            baseline.session_id == config.hello.login.session_id
                && baseline.logon_time_100ns == config.hello.login.logon_time_100ns,
            "helper session disagrees with authenticated grant"
        );
        ensure!(
            baseline.state == ConnectionState::Active && baseline.lock == LockState::Unlocked,
            "broker needs an active unlocked session"
        );
        // The control crate scopes monitor/window geometry and pointer hit
        // queries to physical pixels internally, independently of this thread's
        // inherited DPI context. Desktop motion uses those physical snapshots.
        let windows = WindowTracker::new()?;
        let displays = DisplayTracker::new()?;
        let mut actor = Self {
            config,
            shared,
            output: Some(output),
            notice_seq: 0,
            last_status: None,
            windows,
            displays,
            session,
            session_baseline: baseline,
            session_observing: true,
            run_phase: RunPhase::Allowed,
            next_binding: 1,
            last_attempt: 0,
            binding: None,
        };
        actor.emit(Notice::HelloAck(actor.config.hello_ack.clone()));
        actor.last_status = Some(actor.status());
        Ok(actor)
    }

    fn status(&self) -> Status {
        Status {
            run: self.run_phase,
            binding: self.binding.as_ref().map(Binding::snapshot),
        }
    }

    fn emit(&mut self, notice: Notice) {
        let Some(output) = self.output.as_ref() else {
            return;
        };
        let Some(sequence) = self.notice_seq.checked_add(1) else {
            self.output = None;
            self.revoke_run(false);
            return;
        };
        self.notice_seq = sequence;
        let status = match &notice {
            Notice::Completed { status, .. }
            | Notice::Changed { status, .. }
            | Notice::Stopped { status } => Some(status.clone()),
            Notice::HelloAck(_) => None,
        };
        if output
            .try_send(HelperFrame {
                notice_seq: sequence,
                notice,
            })
            .is_err()
        {
            // Close output immediately so the transport reports uncertainty;
            // the native owner remains alive independently through cleanup.
            self.output = None;
            self.revoke_run(false);
        } else if let Some(status) = status {
            self.last_status = Some(status);
        }
    }

    fn changed(&mut self, reason: ChangeReason) {
        let status = self.status();
        if self.last_status.as_ref() != Some(&status) {
            self.emit(Notice::Changed { reason, status });
        }
    }

    fn revoke_run(&mut self, shutdown: bool) {
        {
            let mut inbox = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            inbox.revoked = true;
            inbox.shutdown |= shutdown;
        }
        self.run_phase = if shutdown || self.run_phase == RunPhase::Stopping {
            RunPhase::Stopping
        } else {
            RunPhase::Revoked
        };
        if let Some(binding) = &mut self.binding {
            binding.start_release(true, self.windows.revision());
        }
    }

    fn revoke_binding(&mut self, id: u64) {
        if id >= self.next_binding {
            self.revoke_run(false);
        } else if let Some(binding) = &mut self.binding
            && binding.status.binding_id == id
        {
            binding.start_release(true, self.windows.revision());
        }
    }

    fn observe(&mut self) -> ChangeReason {
        let mut reason = ChangeReason::CleanupProgress;
        let (revoked, shutdown, binding) = {
            let mut inbox = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            (inbox.revoked, inbox.shutdown, inbox.revoke_binding.take())
        };
        // SAFETY: Config retains both process and explicit manual-reset revoke
        // event handles for this actor's entire native lifetime.
        let external = unsafe { WaitForSingleObject(self.config.revoke.handle(), 0) };
        if revoked || external != WAIT_TIMEOUT || !self.config.host.is_alive().unwrap_or(false) {
            self.revoke_run(shutdown);
        }
        if let Some(id) = binding {
            self.revoke_binding(id);
            reason = ChangeReason::BindingInvalidated;
        }
        if self.session_observing {
            match self.session.try_recv() {
                Ok(Some(change)) if session_invalidated(&self.session_baseline, &change) => {
                    self.revoke_run(false)
                }
                Ok(_) => {}
                Err(anyremote_windows_session::Error::StateChanged) => {
                    // Authentication facts are unavailable while WTS refreshes.
                    // Close the grant rather than authorize from its old cache.
                    self.revoke_run(false);
                }
                Err(error) => {
                    eprintln!("broker session observation ended: {error}");
                    self.session_observing = false;
                    self.revoke_run(false);
                }
            }
        }
        if broker_peer::ensure_default_desktop().is_err() {
            self.revoke_run(false);
        }
        if self
            .windows
            .wait_for_change(self.windows.revision(), Some(Duration::ZERO))
            .is_err()
        {
            self.revoke_run(false);
        }
        // A settings broadcast only requests a refresh. Retire the binding
        // when its retained display identity or physical facts actually change.
        self.displays.take_changed();
        let invalid = self
            .binding
            .as_ref()
            .filter(|binding| binding.status.phase == BindingPhase::Bound)
            .is_some_and(|binding| {
                binding.controller.as_ref().is_some_and(|controller| {
                    controller
                        .display()
                        .snapshot()
                        .map_or(true, |snapshot| snapshot != binding.snapshot)
                })
            });
        if invalid && let Some(binding) = &mut self.binding {
            binding.start_release(true, self.windows.revision());
            reason = ChangeReason::BindingInvalidated;
        }
        match self.run_phase {
            RunPhase::Allowed => reason,
            RunPhase::Revoked => ChangeReason::RunRevoked,
            RunPhase::Stopping => ChangeReason::ShuttingDown,
        }
    }

    fn run(&mut self) -> Result<()> {
        let mut pumped = false;
        loop {
            let reason = self.observe();
            if let Some(binding) = &mut self.binding
                && let Some(recovery) = &mut binding.recovery
                && recovery.due(Instant::now(), self.windows.revision(), pumped)
            {
                binding.release();
            }
            self.changed(reason);
            let operation = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .operation
                .take();
            if let Some((op_id, command)) = operation {
                let outcome = self.mutate(command);
                // Priority revoke can arrive during a native operation. Its
                // actual result is still emitted once before cleanup notices.
                let status = self.status();
                self.shared
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .busy = false;
                self.emit(Notice::Completed {
                    op_id,
                    outcome,
                    status,
                });
                let reason = self.observe();
                self.changed(reason);
                continue;
            }
            if self.run_phase != RunPhase::Allowed
                && self
                    .binding
                    .as_ref()
                    .is_none_or(|binding| binding.controller.is_none())
            {
                // This process has only this native input owner. Binding::release
                // drops it only after release_all returns Ok; its Drop therefore
                // removes an empty process-wide gate. Constructor failures own
                // no input, and actor unwind never reaches this terminal receipt.
                self.emit(Notice::Stopped {
                    status: self.status(),
                });
                return Ok(());
            }
            let timeout = self
                .binding
                .as_ref()
                .and_then(|binding| binding.recovery.as_ref())
                .and_then(|recovery| recovery.next)
                .map_or(INFINITE, |next| {
                    next.saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(u128::from(u32::MAX - 1)) as u32
                });
            let mut handles = vec![self.shared.handle(), self.windows.change_event()];
            if self.run_phase == RunPhase::Allowed {
                handles.push(self.config.host.handle());
                handles.push(self.config.revoke.handle());
            }
            if self.session_observing {
                handles.push(self.session.event());
            }
            // SAFETY: The actor retains all borrowed handles. It pumps only its
            // own messages, including SendMessageCallback completion, with a
            // bounded dispatch so control/authority events cannot starve.
            let wait = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if wait == WAIT_FAILED {
                eprintln!(
                    "broker native wait failed: {}",
                    windows::core::Error::from_thread()
                );
                self.revoke_run(false);
                // A broken wait must not drop an outstanding input ledger.
                // Preserve its owner thread and allow native callbacks to run.
                thread::park_timeout(RETRY_INTERVAL);
            }
            pumped = false;
            for _ in 0..64 {
                let mut message = MSG::default();
                // SAFETY: Stack-owned MSG; this thread's queue only.
                if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    break;
                }
                pumped = true;
                if message.message == WM_QUIT {
                    self.revoke_run(true);
                } else {
                    // SAFETY: The message was obtained from this thread's queue.
                    unsafe {
                        DispatchMessageW(&message);
                    }
                }
            }
        }
    }

    fn mutate(&mut self, command: Mutation) -> Outcome {
        let result = if self.run_phase != RunPhase::Allowed {
            Err(Failure::new(
                FailureKind::StaleBinding,
                "broker grant revoked before operation",
            ))
        } else {
            match command {
                Mutation::Bind(request) => self.bind(request),
                Mutation::Input { binding_id, input } => self.input(binding_id, input),
                Mutation::Release { binding_id, mode } => {
                    if let Some(binding) = self
                        .binding
                        .as_mut()
                        .filter(|binding| binding.status.binding_id == binding_id)
                    {
                        let pending = binding.recovery.is_some();
                        binding.start_release(
                            mode == ReleaseMode::RetireBinding,
                            self.windows.revision(),
                        );
                        if pending {
                            // An explicit ordered request may observe once
                            // after fallback expiry; it never renews the budget.
                            binding.release();
                        }
                        Ok(Value::ReleaseStarted {})
                    } else {
                        Err(Failure::new(
                            FailureKind::StaleBinding,
                            "release belongs to another binding",
                        ))
                    }
                }
            }
        };
        match result {
            Ok(value) => Outcome::Accepted { value },
            Err(error) => Outcome::Rejected { error },
        }
    }

    fn bind(&mut self, request: BindRequest) -> std::result::Result<Value, Failure> {
        if request.attempt.authority_generation != self.config.hello.authority_generation
            || request.attempt.attempt_id <= self.last_attempt
        {
            return Err(Failure::new(
                FailureKind::StaleBinding,
                "stale bind authority or attempt",
            ));
        }
        self.last_attempt = request.attempt.attempt_id;
        if self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.controller.is_some())
        {
            return Err(Failure::new(
                FailureKind::CleanupPending,
                "previous controller has not retired",
            ));
        }
        let displays = self.displays.refresh().map_err(native_failure)?;
        let mut matched = None;
        for display in displays {
            let snapshot = display.snapshot().map_err(native_failure)?;
            if facts(&snapshot) == request.monitor {
                if matched.is_some() {
                    return Err(Failure::new(
                        FailureKind::StaleMapping,
                        "monitor facts are ambiguous",
                    ));
                }
                matched = Some((display, snapshot));
            }
        }
        let (display, snapshot) = matched.ok_or_else(|| {
            Failure::new(FailureKind::StaleMapping, "monitor facts no longer match")
        })?;
        let id = self.next_binding;
        self.next_binding = id.checked_add(1).ok_or_else(|| {
            Failure::new(FailureKind::ObservationLost, "binding identity exhausted")
        })?;
        let mut controller =
            DesktopInputController::new(display, &self.windows).map_err(native_failure)?;
        controller.enable_data_drags();
        self.binding = Some(Binding {
            status: BindingStatus {
                binding_id: id,
                attempt: request.attempt,
                parent_display: request.parent_display,
                monitor: request.monitor,
                phase: BindingPhase::Bound,
                input: input_state(&controller),
                cleanup: None,
            },
            snapshot,
            controller: Some(controller),
            recovery: None,
        });
        Ok(Value::Bound { binding_id: id })
    }

    fn input(&mut self, id: u64, input: InputOp) -> std::result::Result<Value, Failure> {
        let binding = self
            .binding
            .as_mut()
            .filter(|binding| {
                binding.status.binding_id == id && binding.status.phase == BindingPhase::Bound
            })
            .ok_or_else(|| {
                Failure::new(
                    FailureKind::StaleBinding,
                    "binding is absent or cleaning up",
                )
            })?;
        let controller = binding.controller.as_mut().expect("bound controller");
        let keyboard_sequence = match &input {
            InputOp::Keyboard { sequence, .. }
            | InputOp::BeginClick { sequence, .. }
            | InputOp::BeginPointer { sequence, .. } => Some(*sequence),
            _ => None,
        };
        let geometry = &binding.snapshot;
        let result = match input {
            InputOp::Keyboard { sequence, events } => controller
                .keyboard(sequence, &events.iter().map(Into::into).collect::<Vec<_>>())
                .map(|_| ()),
            InputOp::BeginClick {
                sequence,
                epoch,
                point,
                button,
            } => controller
                .begin_click(sequence, epoch, geometry, screen(point), button.into())
                .map(|_| ()),
            InputOp::Move { epoch, point } => {
                controller.move_pointer(epoch, geometry, screen(point))
            }
            InputOp::Button {
                epoch,
                point,
                button,
                down,
            } => controller.button(epoch, geometry, screen(point), button.into(), down),
            InputOp::Wheel {
                epoch,
                point,
                delta,
                horizontal,
            } => controller.wheel(epoch, geometry, screen(point), delta, horizontal),
            InputOp::BeginPointer {
                sequence,
                epoch,
                device,
                contacts,
                ..
            } => {
                let native = broker_contacts(&contacts);
                controller
                    .begin_pointer(sequence, epoch, geometry, broker_device(device), &native)
                    .map(|_| ())
            }
            InputOp::PointerFrame {
                epoch,
                device,
                contacts,
                ..
            } => {
                let native = broker_contacts(&contacts);
                controller.pointer_frame(epoch, geometry, broker_device(device), &native)
            }
        };
        binding.status.cleanup = None;
        match result {
            Ok(()) => Ok(Value::Applied { keyboard_sequence }),
            Err(error) => {
                let failure = control_failure(&error);
                if let Some(cleanup) = &error.cleanup {
                    binding.status.phase = BindingPhase::Releasing;
                    binding.status.cleanup = Some(Cleanup::Pending {
                        error: Failure::new(FailureKind::CleanupPending, cleanup.to_string()),
                    });
                    binding.recovery = Some(Recovery::new(Instant::now(), self.windows.revision()));
                }
                if matches!(
                    failure.kind,
                    FailureKind::ObservationLost | FailureKind::StaleMapping
                ) {
                    binding.start_release(true, self.windows.revision());
                }
                Err(failure)
            }
        }
    }
}

fn session_invalidated(baseline: &SessionSnapshot, change: &SessionChange) -> bool {
    let current = &change.snapshot;
    current.session_id != baseline.session_id
        || current.logon_time_100ns != baseline.logon_time_100ns
        || current.state != ConnectionState::Active
        || current.lock != LockState::Unlocked
        || current.connect_time_100ns != baseline.connect_time_100ns
        || current.disconnect_time_100ns != baseline.disconnect_time_100ns
        || current.protocol != baseline.protocol
        || current.console_session_id != baseline.console_session_id
        || change.causes.lock
        || change.causes.logoff
        || change.causes.remote_disconnect
        || change.causes.console_disconnect
        || change.causes.local_takeover
}

fn facts(snapshot: &DisplaySnapshot) -> MonitorFacts {
    let rect = |r: anyremote_windows_control::Rect| [r.left, r.top, r.right, r.bottom];
    MonitorFacts {
        device_name: snapshot.device_name.clone(),
        bounds: rect(snapshot.bounds),
        virtual_bounds: rect(snapshot.virtual_bounds),
        dpi: snapshot.dpi,
        primary: snapshot.primary,
    }
}

fn screen(point: PresentedPoint) -> ScreenPoint {
    ScreenPoint {
        x: point.screen[0],
        y: point.screen[1],
    }
}

fn broker_device(
    device: crate::broker_protocol::PointerDevice,
) -> anyremote_windows_control::SyntheticPointerDevice {
    match device {
        crate::broker_protocol::PointerDevice::Touch => {
            anyremote_windows_control::SyntheticPointerDevice::Touch
        }
        crate::broker_protocol::PointerDevice::Pen => {
            anyremote_windows_control::SyntheticPointerDevice::Pen
        }
    }
}

fn broker_contacts(
    contacts: &[crate::broker_protocol::PointerContact],
) -> Vec<anyremote_windows_control::PointerContactInput> {
    contacts
        .iter()
        .map(|c| anyremote_windows_control::PointerContactInput {
            id: c.id,
            phase: match c.phase {
                crate::broker_protocol::PointerPhase::Hover => {
                    anyremote_windows_control::PointerContactPhase::Hover
                }
                crate::broker_protocol::PointerPhase::Down => {
                    anyremote_windows_control::PointerContactPhase::Down
                }
                crate::broker_protocol::PointerPhase::Update => {
                    anyremote_windows_control::PointerContactPhase::Update
                }
                crate::broker_protocol::PointerPhase::Up => {
                    anyremote_windows_control::PointerContactPhase::Up
                }
                crate::broker_protocol::PointerPhase::Cancel => {
                    anyremote_windows_control::PointerContactPhase::Cancel
                }
            },
            screen: ScreenPoint {
                x: c.screen[0],
                y: c.screen[1],
            },
            contact_size: c.contact_size,
            pressure: c.pressure,
            tilt: c.tilt,
            rotation: c.rotation,
            pen_flags: c.pen_flags,
        })
        .collect()
}

fn input_state(controller: &DesktopInputController) -> InputState {
    let keyboard = controller.keyboard_state();
    InputState {
        epoch: keyboard.epoch,
        synchronized: keyboard.synchronized,
        pressed: keyboard.pressed.into_iter().map(Into::into).collect(),
        buttons: anyremote_input::Button::ALL
            .into_iter()
            .filter(|button| controller.owns_button(*button))
            .map(Into::into)
            .collect(),
    }
}

fn native_failure(error: ControlNativeError) -> Failure {
    native_failure_ref(&error)
}

fn native_failure_ref(error: &ControlNativeError) -> Failure {
    let kind = match error {
        ControlNativeError::StaleTarget
        | ControlNativeError::StaleGeometry
        | ControlNativeError::StateChanged => FailureKind::StaleMapping,
        ControlNativeError::Closed | ControlNativeError::ObservationLost => {
            FailureKind::ObservationLost
        }
        ControlNativeError::WrongDesktop => FailureKind::WrongDesktop,
        ControlNativeError::StaleInput => FailureKind::StaleInput,
        ControlNativeError::ForeignInput(_) => FailureKind::ForeignInput,
        ControlNativeError::CleanupPending | ControlNativeError::ControllerBusy => {
            FailureKind::CleanupPending
        }
        _ => FailureKind::Native,
    };
    let mut failure = Failure::new(kind, error.to_string());
    if let ControlNativeError::Native { source, .. } = error {
        failure.hresult = Some(source.code().0);
    }
    failure
}

fn control_failure(error: &ControlError) -> Failure {
    let mut failure = match &error.cause {
        ControlFailure::Native(error) => native_failure_ref(error),
        ControlFailure::Keyboard(error) => match &error.cause {
            ReceiveFailure::Backend(error) => native_failure_ref(error),
            ReceiveFailure::PartialInsertion { expected, inserted } => {
                let mut failure = Failure::new(FailureKind::Native, error.to_string());
                failure.partial_repeat = Some(PartialRepeat {
                    requested: *expected,
                    inserted: *inserted,
                });
                failure
            }
            ReceiveFailure::StaleBatch
            | ReceiveFailure::OutOfOrder { .. }
            | ReceiveFailure::ResetRequired => {
                Failure::new(FailureKind::StaleInput, error.to_string())
            }
            ReceiveFailure::KeyAlreadyHeld(_) => {
                Failure::new(FailureKind::ForeignInput, error.to_string())
            }
            _ => Failure::new(FailureKind::InvalidRequest, error.to_string()),
        },
    };
    failure.message = Failure::new(failure.kind, error.to_string()).message;
    failure
}

#[cfg(test)]
#[path = "actor/tests.rs"]
mod tests;
