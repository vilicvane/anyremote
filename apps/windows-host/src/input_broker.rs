//! Process ownership for High desktop input. No input is replayed after delivery uncertainty.
use crate::{broker_launch::ConnectedBroker, broker_protocol as wire, broker_transport};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{CleanupResult, ErrorCode, Failure, InputSnapshot};
use std::{
    cell::RefCell,
    collections::VecDeque,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, ResetEvent, SetEvent},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const NOTICE_CAPACITY: usize = 64;

pub(crate) enum BrokerEvent {
    Completed {
        op_id: u64,
        outcome: wire::Outcome,
        status: Box<wire::Status>,
    },
    Changed,
    Unknown {
        op_id: u64,
        error: String,
    },
    Fault,
}

struct Pending {
    id: u64,
    command: wire::Mutation,
    deadline: Instant,
    reported: bool,
}

struct Observation {
    state: InputSnapshot,
    available: bool,
}

struct Binding {
    status: wire::BindingStatus,
    observation: Arc<Mutex<Observation>>,
    release_started: bool,
    retire_requested: bool,
}

struct Inbox {
    notices: VecDeque<wire::HelperFrame>,
    error: Option<String>,
}

struct Mailbox {
    inbox: Mutex<Inbox>,
    wake: OwnedHandle,
}

impl Mailbox {
    fn new() -> Result<Self> {
        // SAFETY: unnamed, manual-reset event, owned by this mailbox until all tasks exit.
        let handle = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Self {
            inbox: Mutex::new(Inbox {
                notices: VecDeque::new(),
                error: None,
            }),
            // SAFETY: CreateEventW returned a newly owned handle.
            wake: unsafe { OwnedHandle::from_raw_handle(handle.0) },
        })
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.wake.as_raw_handle())
    }

    fn put(&self, frame: Result<wire::HelperFrame>) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        match frame {
            Ok(frame) if inbox.notices.len() < NOTICE_CAPACITY => inbox.notices.push_back(frame),
            Ok(_) => {
                inbox
                    .error
                    .get_or_insert_with(|| "broker notice queue overflow".into());
            }
            Err(error) => {
                inbox.error.get_or_insert_with(|| format!("{error:#}"));
            }
        }
        // SAFETY: event is retained; setting under the inbox lock prevents lost wakeups.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }

    fn drain(&self) -> (VecDeque<wire::HelperFrame>, Option<String>) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        let result = (std::mem::take(&mut inbox.notices), inbox.error.take());
        // SAFETY: producers use this same lock before signaling the retained event.
        unsafe {
            let _ = ResetEvent(self.handle());
        }
        result
    }

    fn peer_exited(&self, result: Result<()>) {
        if let Err(error) = result {
            self.put(Err(error));
            return;
        }
        // Process exit is only a wakeup. The reader must drain final frames
        // before its EOF can make an outstanding operation uncertain.
        let _inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the mailbox retains the event; the inbox lock orders reset.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

/// Constructed before the native actor moves to its own thread. It retains the
/// helper and its channel independently of any attachment's lifetime.
pub(crate) struct InputBroker {
    _peer: Arc<crate::broker_peer::Peer>,
    revoke: Arc<broker_transport::Event>,
    writer: mpsc::Sender<wire::HostFrame>,
    tasks: Vec<JoinHandle<()>>,
    mailbox: Arc<Mailbox>,
    progress: Progress,
    exit_reported: bool,
}

impl InputBroker {
    pub async fn start(mut connected: ConnectedBroker, authority_generation: u64) -> Result<Self> {
        let nonce = parse_nonce(&connected.nonce)?;
        let hello = wire::HostHello {
            version: wire::VERSION,
            run_nonce: nonce,
            host: connected.login.host.clone(),
            expected_helper: connected.login.helper.clone(),
            authority_generation,
            login: connected.login.medium.login.clone(),
        };
        let frame = wire::HostFrame::Hello(hello);
        frame.validate()?;
        broker_transport::write_frame(
            &mut connected.connection,
            &frame,
            connected.startup.deadline.remaining()?.min(TIMEOUT),
        )
        .await?;
        let reply: wire::HelperFrame = broker_transport::read_frame(
            &mut connected.connection,
            Some(connected.startup.deadline.remaining()?.min(TIMEOUT)),
        )
        .await?;
        reply.validate()?;
        let wire::Notice::HelloAck(ack) = &reply.notice else {
            bail!("broker did not acknowledge startup");
        };
        ensure!(
            reply.notice_seq == 1
                && ack.version == wire::VERSION
                && ack.run_nonce == nonce
                && ack.host == connected.login.host
                && ack.helper == connected.login.helper
                && ack.host_token == connected.login.medium
                && ack.helper_token == connected.login.high
                && ack.linked_medium_authentication_id == connected.login.medium_authentication_id,
            "broker handshake differs from authenticated native peers"
        );
        eprintln!(
            "{}",
            serde_json::json!({
                "event": "input_broker_authenticated", "notice_seq": reply.notice_seq,
                "version": ack.version, "authority_generation": authority_generation,
                "run_nonce": connected.nonce, "host": ack.host, "helper": ack.helper,
                "host_token": ack.host_token, "helper_token": ack.helper_token,
                "linked_medium_authentication_id": ack.linked_medium_authentication_id,
            })
        );
        let mailbox = Arc::new(Mailbox::new()?);
        let revoke = Arc::new(connected.revoke);
        let (mut reader, mut output) = tokio::io::split(connected.connection);
        let (writer, mut commands) = mpsc::channel::<wire::HostFrame>(4);
        let read_mailbox = mailbox.clone();
        let read_revoke = revoke.clone();
        let read = tokio::spawn(async move {
            loop {
                let result = broker_transport::read_frame(&mut reader, None).await;
                let failed = result.is_err();
                read_mailbox.put(result);
                if failed {
                    let _ = read_revoke.signal();
                    break;
                }
            }
        });
        let write_mailbox = mailbox.clone();
        let write_revoke = revoke.clone();
        let write = tokio::spawn(async move {
            while let Some(frame) = commands.recv().await {
                if let Err(error) =
                    broker_transport::write_frame(&mut output, &frame, TIMEOUT).await
                {
                    let _ = write_revoke.signal();
                    write_mailbox.put(Err(error.into()));
                    break;
                }
            }
        });
        let exit_peer = connected.peer.clone();
        let exit_mailbox = mailbox.clone();
        let exited = tokio::spawn(async move {
            exit_mailbox.peer_exited(exit_peer.wait_for_exit().await);
        });
        let broker = Self {
            _peer: connected.peer,
            revoke,
            writer,
            tasks: vec![read, write, exited],
            mailbox,
            progress: Progress {
                notice_seq: reply.notice_seq,
                next_operation: 1,
                pending: None,
                binding: None,
                failure: None,
                stopping: false,
                stopped: false,
                generation: authority_generation,
                observed_run: wire::RunPhase::Allowed,
            },
            exit_reported: false,
        };
        connected.startup.disarm();
        Ok(broker)
    }

    pub fn event(&self) -> HANDLE {
        self.mailbox.handle()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.progress
            .pending
            .as_ref()
            .filter(|p| !p.reported)
            .map(|p| p.deadline)
    }
    pub fn busy(&self) -> bool {
        self.progress.pending.is_some()
    }
    pub fn pending_id(&self) -> Option<u64> {
        self.progress.pending.as_ref().map(|p| p.id)
    }
    pub fn generation(&self) -> u64 {
        self.progress.generation
    }
    pub fn notice_seq(&self) -> u64 {
        self.progress.notice_seq
    }
    pub fn failure(&self) -> Option<&str> {
        self.progress.failure.as_deref()
    }

    pub fn switch_ready(&self) -> bool {
        self.progress.switch_ready()
    }

    pub fn bind(&mut self, request: wire::BindRequest) -> Result<u64> {
        ensure!(
            request.attempt.authority_generation == self.progress.generation,
            "bind authority generation differs"
        );
        ensure!(
            self.switch_ready(),
            "previous broker binding has not retired"
        );
        self.operation(wire::Mutation::Bind(request))
    }

    pub fn input(&mut self, binding_id: u64, input: wire::InputOp) -> Result<u64> {
        let binding = self
            .progress
            .binding
            .as_ref()
            .context("broker binding is absent")?;
        ensure!(
            binding.status.binding_id == binding_id
                && !binding.retire_requested
                && binding.status.phase == wire::BindingPhase::Bound,
            "broker binding is not admitting input"
        );
        ensure!(
            !binding.release_started || binding.status.cleanup == Some(wire::Cleanup::Complete {}),
            "broker cleanup remains pending"
        );
        let id = self.operation(wire::Mutation::Input { binding_id, input })?;
        self.progress
            .binding
            .as_mut()
            .expect("binding checked")
            .release_started = false;
        Ok(id)
    }

    fn operation(&mut self, command: wire::Mutation) -> Result<u64> {
        ensure!(
            self.progress.failure.is_none() && !self.progress.stopping,
            "input broker is unavailable"
        );
        ensure!(
            self.progress.pending.is_none(),
            "input broker operation already outstanding"
        );
        let id = self.progress.next_operation;
        let next = id
            .checked_add(1)
            .context("broker operation sequence exhausted")?;
        let frame = wire::HostFrame::Operation {
            op_id: id,
            command: command.clone(),
        };
        frame.validate()?;
        if let Err(error) = self.writer.try_send(frame) {
            self.mailbox.put(Err(anyhow::anyhow!(
                "broker command queue unavailable: {error}"
            )));
            bail!("broker command queue unavailable before dispatch");
        }
        self.progress.next_operation = next;
        self.progress.pending = Some(Pending {
            id,
            command,
            deadline: Instant::now() + TIMEOUT,
            reported: false,
        });
        if let Some(binding) = &self.progress.binding {
            binding
                .observation
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .available = false;
        }
        Ok(id)
    }

    pub fn controller(this: &Rc<RefCell<Self>>, binding_id: u64) -> Result<BrokerInput> {
        let broker = this.borrow();
        ensure!(
            broker.progress.failure.is_none() && !broker.progress.stopping,
            "broker authority ended before attachment commit"
        );
        let binding = broker
            .progress
            .binding
            .as_ref()
            .filter(|b| b.status.binding_id == binding_id)
            .context("broker returned no matching binding")?;
        ensure!(
            binding.status.phase == wire::BindingPhase::Bound && !binding.retire_requested,
            "broker binding retired before attachment commit"
        );
        Ok(BrokerInput {
            broker: this.clone(),
            binding_id,
            observation: binding.observation.clone(),
        })
    }

    pub fn status(&self) -> Option<&wire::BindingStatus> {
        self.progress.binding.as_ref().map(|b| &b.status)
    }

    pub fn release(&mut self, binding_id: u64, retire: bool) -> Result<()> {
        let binding = self
            .progress
            .binding
            .as_mut()
            .filter(|b| b.status.binding_id == binding_id)
            .context("release belongs to an expired broker binding")?;
        if !retire && cleanup_in_progress(&binding.status) {
            // The native controller can begin cleanup while rejecting input.
            // Adopt that obligation without restarting its retry budget or
            // writing a Release for every subsequent cleanup notice.
            binding.release_started = true;
            return Ok(());
        }
        if binding.status.phase == wire::BindingPhase::Retired || binding.retire_requested {
            return Ok(());
        }
        if retire
            || self
                .progress
                .pending
                .as_ref()
                .is_some_and(|p| matches!(p.command, wire::Mutation::Input { .. }))
        {
            self.progress
                .binding
                .as_mut()
                .expect("checked binding")
                .retire_requested = true;
            self.send_priority(wire::HostFrame::Revoke {
                scope: wire::RevokeScope::Binding { binding_id },
                reason: wire::RevokeReason::ViewReplaced,
            })?;
        } else if !binding.release_started {
            self.operation(wire::Mutation::Release {
                binding_id,
                mode: wire::ReleaseMode::KeepBinding,
            })?;
            self.progress
                .binding
                .as_mut()
                .expect("checked binding")
                .release_started = true;
        }
        Ok(())
    }

    /// An explicit user Release may request one more native observation after
    /// cleanup stalls. Automatic release/poll paths must never call this: each
    /// response wakes their scheduler, which would otherwise create an IPC loop.
    pub fn reobserve_cleanup(&mut self, binding_id: u64) -> Result<()> {
        if self.busy() || self.progress.failure.is_some() || self.progress.stopping {
            return Ok(());
        }
        let binding = self
            .progress
            .binding
            .as_ref()
            .filter(|binding| binding.status.binding_id == binding_id)
            .context("cleanup observation belongs to an expired broker binding")?;
        if cleanup_in_progress(&binding.status) {
            self.operation(wire::Mutation::Release {
                binding_id,
                mode: wire::ReleaseMode::KeepBinding,
            })?;
            self.progress
                .binding
                .as_mut()
                .expect("checked binding")
                .release_started = true;
        }
        Ok(())
    }

    pub fn retiring(&self, id: u64) -> bool {
        self.progress.binding.as_ref().is_some_and(|b| {
            b.status.binding_id == id
                && (self.progress.stopping
                    || b.retire_requested
                    || matches!(
                        b.status.phase,
                        wire::BindingPhase::Retiring | wire::BindingPhase::Retired
                    ))
        })
    }

    pub fn cleanup(&self, binding_id: u64) -> CleanupResult {
        let Some(binding) = self
            .progress
            .binding
            .as_ref()
            .filter(|b| b.status.binding_id == binding_id)
        else {
            return pending("broker binding cleanup identity is unavailable");
        };
        if self.progress.pending.is_some() {
            return pending("broker operation outcome is still pending");
        }
        if binding.retire_requested && binding.status.phase != wire::BindingPhase::Retired {
            return pending("broker controller retirement remains pending");
        }
        binding.status.cleanup.as_ref().map_or_else(
            || pending("broker cleanup has not completed"),
            cleanup_result,
        )
    }

    pub fn shutdown(&mut self) {
        if self.progress.stopping {
            return;
        }
        self.progress.stopping = true;
        if let Some(binding) = &mut self.progress.binding {
            binding.retire_requested = true;
        }
        let _ = self.send_priority(wire::HostFrame::Shutdown {});
    }

    /// Normal host shutdown requires both terminal native proof and the exact
    /// process lifetime ending. Neither an empty binding nor process exit alone
    /// proves this barrier. Deadline expiry never terminates the helper.
    pub fn shutdown_cleanup(&mut self) -> CleanupResult {
        let result = terminal_cleanup(
            self.progress.stopped,
            self._peer.is_alive().map(|alive| !alive),
        );
        if matches!(result, CleanupResult::Complete) && !self.exit_reported {
            self.exit_reported = true;
            eprintln!(
                "{}",
                serde_json::json!({
                    "event": "input_broker_shutdown_complete", "notice_seq": self.progress.notice_seq,
                    "helper": { "pid": self._peer.identity().pid, "created_100ns": self._peer.identity().created_100ns },
                    "helper_exited": true, "next_operation_id": self.progress.next_operation,
                    "binding_id": self.progress.binding.as_ref().map(|b| b.status.binding_id),
                })
            );
        }
        result
    }

    fn send_priority(&mut self, frame: wire::HostFrame) -> Result<()> {
        if let Err(error) = self.writer.try_send(frame) {
            let _ = self.revoke.signal();
            self.progress
                .failure
                .get_or_insert_with(|| format!("broker revocation channel failed: {error}"));
            bail!("broker revocation channel failed");
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Vec<BrokerEvent> {
        let (frames, failure) = self.mailbox.drain();
        let mut events = Vec::new();
        for frame in frames {
            let terminal = matches!(frame.notice, wire::Notice::Stopped { .. });
            let pending_operation_id = self.progress.pending.as_ref().map(|pending| pending.id);
            if let Err(error) = self.progress.apply_frame(frame, &mut events) {
                self.fault(format!("broker protocol: {error:#}"), &mut events);
                break;
            }
            if terminal {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event": "input_broker_stopped", "notice_seq": self.progress.notice_seq,
                        "helper": { "pid": self._peer.identity().pid, "created_100ns": self._peer.identity().created_100ns },
                        "binding_id": self.progress.binding.as_ref().map(|b| b.status.binding_id),
                        "binding_phase": self.progress.binding.as_ref().map(|b| b.status.phase),
                        "cleanup_complete": true, "pending_operation_id": pending_operation_id,
                        "next_operation_id": self.progress.next_operation,
                    })
                );
            }
        }
        if let Some(error) = failure
            && !self.progress.stopped
        {
            self.fault(error, &mut events);
        }
        if self
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.fault(
                "broker operation timed out; it may have applied input".into(),
                &mut events,
            );
        }
        events
    }

    fn fault(&mut self, error: String, events: &mut Vec<BrokerEvent>) {
        if self.progress.failure.is_none() {
            self.progress.failure = Some(error.clone());
            let _ = self.revoke.signal();
            if let Some(binding) = &mut self.progress.binding {
                binding.retire_requested = true;
                binding
                    .observation
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .available = false;
            }
            events.push(BrokerEvent::Fault);
        }
        if let Some(pending) = &mut self.progress.pending
            && !pending.reported
        {
            pending.reported = true;
            events.push(BrokerEvent::Unknown {
                op_id: pending.id,
                error,
            });
        }
    }
}

// The wire/ownership reducer has no native handles or transport, so ordering
// and lost-outcome cleanup can be checked without launching an elevated process.
struct Progress {
    notice_seq: u64,
    next_operation: u64,
    pending: Option<Pending>,
    binding: Option<Binding>,
    failure: Option<String>,
    stopping: bool,
    stopped: bool,
    generation: u64,
    observed_run: wire::RunPhase,
}

impl Progress {
    fn switch_ready(&self) -> bool {
        self.pending.is_none()
            && self.binding.as_ref().is_none_or(|b| {
                b.status.phase == wire::BindingPhase::Retired
                    && b.status.cleanup == Some(wire::Cleanup::Complete {})
            })
    }
    fn apply_frame(
        &mut self,
        frame: wire::HelperFrame,
        events: &mut Vec<BrokerEvent>,
    ) -> Result<()> {
        ensure!(
            !self.stopped,
            "broker sent a notice after terminal shutdown"
        );
        frame.validate()?;
        ensure!(
            frame.notice_seq
                == self
                    .notice_seq
                    .checked_add(1)
                    .context("notice sequence exhausted")?,
            "broker notice sequence is not contiguous"
        );
        self.notice_seq = frame.notice_seq;
        match frame.notice {
            wire::Notice::HelloAck(_) => bail!("duplicate broker startup acknowledgment"),
            wire::Notice::Completed {
                op_id,
                outcome,
                status,
            } => {
                let pending = self
                    .pending
                    .as_ref()
                    .context("unsolicited broker operation result")?;
                ensure!(
                    pending.id == op_id,
                    "broker operation result identity differs"
                );
                validate_result(&pending.command, &outcome, &status)?;
                let reported = pending.reported;
                let command = pending.command.clone();
                self.apply_status(&status, Some(&command))?;
                self.pending = None;
                if let Some(binding) = &self.binding {
                    binding
                        .observation
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .available = true;
                }
                if !reported {
                    events.push(BrokerEvent::Completed {
                        op_id,
                        outcome,
                        status: Box::new(status),
                    });
                }
                events.push(BrokerEvent::Changed);
            }
            wire::Notice::Changed { status, .. } => {
                self.apply_status(&status, None)?;
                events.push(BrokerEvent::Changed);
            }
            wire::Notice::Stopped { status } => {
                self.apply_status(&status, None)?;
                // A terminal revoke can beat a frame not yet decoded by the
                // helper. Stopped proves cleanup, never whether that op ran.
                if let Some(pending) = self.pending.take()
                    && !pending.reported
                {
                    events.push(BrokerEvent::Unknown {
                        op_id: pending.id,
                        error:
                            "helper stopped without an operation outcome; cleanup is now confirmed"
                                .into(),
                    });
                }
                ensure!(
                    self.switch_ready(),
                    "broker stopped without terminal cleanup proof"
                );
                self.stopped = true;
                events.push(BrokerEvent::Changed);
            }
        }
        Ok(())
    }

    fn apply_status(
        &mut self,
        status: &wire::Status,
        command: Option<&wire::Mutation>,
    ) -> Result<()> {
        ensure!(
            matches!(
                (self.observed_run, status.run),
                (wire::RunPhase::Allowed, _)
                    | (
                        wire::RunPhase::Revoked,
                        wire::RunPhase::Revoked | wire::RunPhase::Stopping
                    )
                    | (wire::RunPhase::Stopping, wire::RunPhase::Stopping)
            ),
            "broker restored revoked run authority"
        );
        self.observed_run = status.run;
        if status.run != wire::RunPhase::Allowed {
            self.stopping = true;
        }
        match (&mut self.binding, &status.binding) {
            (None, None) => {}
            (Some(old), None) => ensure!(
                old.status.phase == wire::BindingPhase::Retired,
                "broker discarded native binding ownership"
            ),
            (slot, Some(new)) => {
                let new_bind = matches!(command, Some(wire::Mutation::Bind(request)) if new.attempt == request.attempt && new.parent_display == request.parent_display && new.monitor == request.monitor);
                if slot
                    .as_ref()
                    .is_some_and(|old| old.status.binding_id == new.binding_id)
                {
                    let old = slot.as_mut().expect("matching binding");
                    ensure!(
                        old.status.attempt == new.attempt
                            && old.status.parent_display == new.parent_display
                            && old.status.monitor == new.monitor,
                        "broker rebound existing display identity"
                    );
                    ensure!(
                        !(old.status.phase == wire::BindingPhase::Retired
                            && new.phase != wire::BindingPhase::Retired),
                        "broker resurrected retired binding"
                    );
                    ensure!(
                        old.status.phase != wire::BindingPhase::Retiring
                            || matches!(
                                new.phase,
                                wire::BindingPhase::Retiring | wire::BindingPhase::Retired
                            ),
                        "broker reopened a retiring binding"
                    );
                    old.status = new.clone();
                    // Record native cleanup even if a later notice in the same
                    // drain completes it before the public request is handled.
                    old.release_started |= new.cleanup.is_some();
                    let mut observed = old.observation.lock().unwrap_or_else(|e| e.into_inner());
                    observed.state = snapshot(&new.input);
                    observed.available = self.pending.is_none();
                } else {
                    ensure!(
                        new_bind
                            && slot
                                .as_ref()
                                .is_none_or(|old| old.status.phase == wire::BindingPhase::Retired),
                        "unsolicited or overlapping broker binding"
                    );
                    *slot = Some(Binding {
                        status: new.clone(),
                        observation: Arc::new(Mutex::new(Observation {
                            state: snapshot(&new.input),
                            available: false,
                        })),
                        release_started: false,
                        retire_requested: self.stopping || self.failure.is_some(),
                    });
                }
            }
        }
        Ok(())
    }
}

impl Drop for InputBroker {
    fn drop(&mut self) {
        if !self.progress.stopped {
            let _ = self.revoke.signal();
        }
        // Closing transport revokes the helper; it does not terminate its native actor.
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A view only keeps a reference to broker ownership. Dropping it requests
/// retirement; the supervisor still holds the actual cleanup obligation.
pub(crate) struct BrokerInput {
    broker: Rc<RefCell<InputBroker>>,
    binding_id: u64,
    observation: Arc<Mutex<Observation>>,
}

impl BrokerInput {
    pub fn id(&self) -> u64 {
        self.binding_id
    }
    pub fn last_snapshot(&self) -> InputSnapshot {
        self.observation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }
    pub fn snapshot(&self) -> Option<InputSnapshot> {
        let observed = self.observation.lock().unwrap_or_else(|e| e.into_inner());
        observed.available.then(|| observed.state.clone())
    }
    pub fn release_all(&mut self) -> Result<()> {
        let mut broker = self.broker.borrow_mut();
        broker.release(self.binding_id, false)?;
        let cleanup = broker.cleanup(self.binding_id);
        ensure!(matches!(cleanup, CleanupResult::Complete), "{cleanup:?}");
        Ok(())
    }
}

impl Drop for BrokerInput {
    fn drop(&mut self) {
        let _ = self.broker.borrow_mut().release(self.binding_id, true);
    }
}

fn cleanup_in_progress(status: &wire::BindingStatus) -> bool {
    matches!(
        status.phase,
        wire::BindingPhase::Releasing | wire::BindingPhase::Retiring
    ) && matches!(status.cleanup, Some(wire::Cleanup::Pending { .. }))
}

fn validate_result(
    command: &wire::Mutation,
    outcome: &wire::Outcome,
    status: &wire::Status,
) -> Result<()> {
    match command {
        wire::Mutation::Bind(request) => {
            if let wire::Outcome::Accepted { value } = outcome {
                let wire::Value::Bound { binding_id } = value else {
                    bail!("bind result type differs");
                };
                ensure!(
                    status.binding.as_ref().is_some_and(
                        |b| b.binding_id == *binding_id && b.attempt == request.attempt
                    ),
                    "bound identity differs"
                );
            }
        }
        wire::Mutation::Input { binding_id, .. } | wire::Mutation::Release { binding_id, .. } => {
            ensure!(
                status
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.binding_id == *binding_id),
                "input result lost exact binding"
            );
        }
    }
    if let wire::Outcome::Accepted { value } = outcome {
        match (command, value) {
            (wire::Mutation::Bind(_), wire::Value::Bound { .. })
            | (wire::Mutation::Release { .. }, wire::Value::ReleaseStarted {}) => {}
            (wire::Mutation::Input { input, .. }, wire::Value::Applied { keyboard_sequence }) => {
                let expected = match input {
                    wire::InputOp::Keyboard { sequence, .. }
                    | wire::InputOp::BeginClick { sequence, .. } => Some(*sequence),
                    _ => None,
                };
                ensure!(
                    *keyboard_sequence == expected,
                    "broker acknowledged another keyboard sequence"
                );
            }
            _ => bail!("broker result does not match mutation"),
        }
    }
    Ok(())
}

pub(crate) fn snapshot(state: &wire::InputState) -> InputSnapshot {
    InputSnapshot {
        keyboard: state.keyboard_state().into(),
        buttons: state
            .buttons
            .iter()
            .map(|b| {
                let native: anyremote_input::Button = (*b).into();
                native.into()
            })
            .collect(),
    }
}

pub(crate) fn cleanup_result(cleanup: &wire::Cleanup) -> CleanupResult {
    match cleanup {
        wire::Cleanup::Complete {} => CleanupResult::Complete,
        wire::Cleanup::Pending { error } => pending(&error.message),
    }
}

pub(crate) fn pending(message: &str) -> CleanupResult {
    CleanupResult::Pending {
        error: Failure {
            code: ErrorCode::CleanupPending,
            message: message.into(),
        },
    }
}

fn terminal_cleanup(stopped: bool, exited: Result<bool>) -> CleanupResult {
    if !stopped {
        return pending("input helper has not confirmed terminal native cleanup");
    }
    match exited {
        Ok(true) => CleanupResult::Complete,
        Ok(false) => {
            pending("input helper confirmed cleanup but its retained process is still running")
        }
        Err(error) => pending(&format!(
            "input helper process exit is unconfirmed: {error:#}"
        )),
    }
}

fn parse_nonce(value: &str) -> Result<[u8; 32]> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid broker nonce"
    );
    let mut result = [0; 32];
    for (index, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)?;
    }
    Ok(result)
}

#[cfg(test)]
#[path = "input_broker/tests.rs"]
pub(crate) mod tests;
