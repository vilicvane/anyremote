//! Route asynchronous helper outcomes to their original public requests once.
use super::*;
use crate::{
    broker_protocol as wire,
    input_broker::{self, BrokerEvent},
    media_ipc::MonitorSpec,
};
use anyremote_session::{Attachment, InputSnapshot};
use anyremote_windows_control::DisplaySnapshot;

const QUEUE_CAPACITY: usize = 64;

pub(super) struct AttachWait {
    connection: u64,
    request: ControlRequest,
    pub(super) deadline: Instant,
}

pub(super) struct Request {
    connection: u64,
    request: InputRequest,
    claimed_lease: bool,
    activity: bool,
}

impl Request {
    fn terminal(
        self,
        sequence: Option<u64>,
        outcome: InputOutcome,
        state: Option<InputSnapshot>,
        cleanup: Option<CleanupResult>,
    ) -> ServerEvent {
        ServerEvent::InputResult {
            request_id: self.request.id,
            attachment: self.request.attachment,
            sequence,
            outcome,
            state,
            cleanup,
        }
    }
}

#[derive(Default)]
pub(super) struct PendingRequests(std::collections::VecDeque<Request>);

impl PendingRequests {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn push(&mut self, request: Request) -> std::result::Result<(), Box<Request>> {
        if self.0.len() == QUEUE_CAPACITY {
            Err(Box::new(request))
        } else {
            self.0.push_back(request);
            Ok(())
        }
    }
    fn pop_front(&mut self) -> Option<Request> {
        self.0.pop_front()
    }
    fn retire(&mut self, attachment: u64) -> Vec<Request> {
        let mut rejected = Vec::new();
        for request in std::mem::take(&mut self.0) {
            if request.request.attachment == attachment {
                rejected.push(request);
            } else {
                self.0.push_back(request);
            }
        }
        rejected
    }
}

struct Completion {
    sequence: Option<u64>,
    outcome: InputOutcome,
    state: Option<InputSnapshot>,
    cleanup: Option<CleanupResult>,
    needs_release: bool,
}

fn completed_input(outcome: wire::Outcome, status: wire::Status) -> Completion {
    let state = status
        .binding
        .as_ref()
        .map(|b| input_broker::snapshot(&b.input));
    let cleanup = status
        .binding
        .as_ref()
        .and_then(|b| b.cleanup.as_ref())
        .map(input_broker::cleanup_result);
    let (sequence, outcome) = match outcome {
        wire::Outcome::Accepted { value }
            if !matches!(cleanup, Some(CleanupResult::Pending { .. })) =>
        {
            let sequence = match value {
                wire::Value::Applied { keyboard_sequence } => keyboard_sequence,
                _ => None,
            };
            (sequence, InputOutcome::Accepted)
        }
        wire::Outcome::Accepted { value } => (
            None,
            InputOutcome::Rejected {
                error: Runtime::failure(
                    ErrorCode::CleanupPending,
                    if matches!(value, wire::Value::ReleaseStarted {}) {
                        "native input cleanup remains pending"
                    } else {
                        "input applied but native cleanup remains pending"
                    },
                ),
            },
        ),
        wire::Outcome::Rejected { error } => (
            None,
            InputOutcome::Rejected {
                error: Runtime::failure(ErrorCode::InputRejected, error.message),
            },
        ),
    };
    let needs_release = matches!(cleanup, Some(CleanupResult::Pending { .. }))
        || matches!(outcome, InputOutcome::Rejected { .. })
            && cleanup.is_none()
            && state.as_ref().is_some_and(|s| !s.keyboard.synchronized);
    Completion {
        sequence,
        outcome,
        state,
        cleanup,
        needs_release,
    }
}

pub(super) enum Work {
    Bind {
        operation: u64,
        connection: u64,
        request: RequestId,
        attempt: u64,
        generation: u64,
        target: TrackedDisplay,
        snapshot: DisplaySnapshot,
        cancelled: bool,
    },
    Input {
        operation: u64,
        route: Request,
    },
}

enum Dispatch {
    Pending(u64),
    Released(CleanupResult),
}

impl Work {
    fn operation(&self) -> u64 {
        match self {
            Self::Bind { operation, .. } | Self::Input { operation, .. } => *operation,
        }
    }
}

impl Runtime {
    pub(super) fn cancel_broker_attach_for_desktop(&mut self, error: &Failure) {
        if let Some(wait) = self.broker_attach_wait.take() {
            self.control_event(
                wait.connection,
                ServerEvent::Error {
                    request_id: wait.request.id,
                    attachment: None,
                    error: error.clone(),
                },
            );
        }
        if let Some(Work::Bind { cancelled, .. }) = &mut self.broker_work {
            *cancelled = true;
        }
    }
    pub(super) fn defer_broker_attach(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        if !matches!(
            request.command,
            Command::Attach { .. } | Command::AttachDesktop { .. }
        ) || self.active.is_some()
        {
            return Ok(false);
        }
        ensure!(
            self.broker_attach_wait.is_none(),
            "another attachment request is awaiting broker retirement"
        );
        let Some(broker) = &self.input_broker else {
            return Ok(false);
        };
        let broker = broker.borrow();
        if broker.switch_ready() {
            return Ok(false);
        }
        ensure!(
            self.broker_work.is_none(),
            "another broker attachment or input request is outstanding"
        );
        ensure!(
            broker.failure().is_none(),
            "input helper outcome is unknown; cleanup cannot be confirmed"
        );
        self.broker_attach_wait = Some(AttachWait {
            connection,
            request: request.clone(),
            deadline: Instant::now() + Duration::from_secs(5),
        });
        Ok(true)
    }

    pub(super) fn begin_broker_bind(
        &mut self,
        connection: u64,
        request: RequestId,
        target: TrackedDisplay,
        snapshot: DisplaySnapshot,
    ) -> Result<()> {
        let broker = self
            .input_broker
            .as_ref()
            .context("input broker is absent")?;
        let attempt = self.broker_attempt;
        self.broker_attempt = attempt
            .checked_add(1)
            .context("bind attempt sequence exhausted")?;
        let generation = self.authority.info().generation;
        let spec = MonitorSpec::from_snapshot(&snapshot);
        let operation = broker.borrow_mut().bind(wire::BindRequest {
            attempt: wire::BindAttempt {
                authority_generation: generation,
                attempt_id: attempt,
            },
            parent_display: wire::ParentDisplayStamp {
                display_id: spec.display_id,
                topology_revision: spec.revision,
            },
            monitor: wire::MonitorFacts {
                device_name: spec.device_name,
                bounds: spec.bounds,
                virtual_bounds: spec.virtual_bounds,
                dpi: spec.dpi,
                primary: spec.primary,
            },
        })?;
        self.broker_work = Some(Work::Bind {
            operation,
            connection,
            request,
            attempt,
            generation,
            target,
            snapshot,
            cancelled: false,
        });
        Ok(())
    }

    pub(super) fn cancel_broker_bind(&mut self, connection: u64) {
        if self
            .broker_attach_wait
            .as_ref()
            .is_some_and(|wait| wait.connection == connection)
        {
            self.broker_attach_wait = None;
        }
        if let Some(Work::Bind {
            connection: owner,
            cancelled,
            ..
        }) = &mut self.broker_work
            && *owner == connection
        {
            *cancelled = true;
        }
    }

    pub(super) fn broker_input_request(&mut self, connection: u64, request: InputRequest) {
        let route = Request {
            connection,
            request,
            claimed_lease: false,
            activity: false,
        };
        if let Err(error) = route.request.validate() {
            self.finish_broker_input(
                route,
                None,
                InputOutcome::Rejected {
                    error: Self::failure(ErrorCode::InvalidRequest, error),
                },
                None,
                None,
            );
            return;
        }
        let busy = self
            .input_broker
            .as_ref()
            .is_some_and(|broker| broker.borrow().busy());
        if busy && matches!(route.request.command, InputCommand::Release) {
            // Priority revoke retires an in-flight binding; never queue a focus
            // release behind user input, or pretend its outcome is already known.
            let cleanup = self.request_input_release();
            let state = self
                .active
                .as_ref()
                .and_then(ActiveAttachment::input_snapshot);
            let reported = state
                .as_ref()
                .filter(|s| !s.keyboard.synchronized)
                .map(|_| cleanup);
            self.finish_broker_input(
                route,
                None,
                InputOutcome::Rejected {
                    error: Self::failure(
                        ErrorCode::CleanupPending,
                        "input helper cleanup remains pending",
                    ),
                },
                state,
                reported,
            );
            self.retire_broker_if_needed();
            return;
        }
        if busy || !self.broker_queue.is_empty() {
            if let Err(route) = self.broker_queue.push(route) {
                self.finish_broker_input(
                    *route,
                    None,
                    InputOutcome::Rejected {
                        error: Self::failure(
                            ErrorCode::InputRejected,
                            "input helper request queue overflow",
                        ),
                    },
                    None,
                    None,
                );
                self.retire_unsolicited(RetirementReason::Failure(Self::failure(
                    ErrorCode::InputRejected,
                    "input helper request queue overflow",
                )));
            }
        } else {
            self.dispatch_broker_input(route);
        }
    }

    fn dispatch_broker_input(&mut self, mut route: Request) {
        let result = (|| -> Result<Dispatch> {
            route.request.validate()?;
            let release_only = matches!(
                route.request.command,
                InputCommand::Release | InputCommand::Button { down: false, .. }
            ) || matches!(&route.request.command, InputCommand::Keyboard { events, .. } if events.iter().all(|event| matches!(event, anyremote_session::KeyboardEvent::KeyEvent { down: false, .. })));
            if !release_only {
                ensure!(
                    self.authority.allowed(),
                    "Windows session authority was revoked"
                );
                self.observe_displays(false);
                ensure!(
                    self.display_fault.is_none(),
                    "display observation is unavailable"
                );
            }
            self.state
                .attachment(route.connection, route.request.attachment)?;
            let active = self
                .active
                .as_ref()
                .filter(|a| {
                    a.identity.id == route.request.attachment
                        && a.identity.connection_id == route.connection
                })
                .context("attachment is no longer active")?;
            let binding_id = active
                .broker_input()
                .context("attachment is not broker-owned")?
                .id();
            let broker = self
                .input_broker
                .as_ref()
                .context("input broker is absent")?
                .clone();
            ensure!(
                broker.borrow().generation() == self.authority.info().generation,
                "input helper authority changed"
            );
            if matches!(route.request.command, InputCommand::Release) {
                let before = broker.borrow().pending_id();
                let cleanup = self.request_input_release();
                let after = broker.borrow().pending_id();
                return Ok(match (before != after).then_some(after).flatten() {
                    Some(operation) => Dispatch::Pending(operation),
                    None => Dispatch::Released(cleanup),
                });
            }
            let resetting = matches!(&route.request.command, InputCommand::Keyboard { events, .. } if matches!(events.as_slice(), [anyremote_session::KeyboardEvent::KeyboardReset { .. }]))
                || matches!(
                    route.request.command,
                    InputCommand::BeginClick { .. } | InputCommand::BeginPointer { .. }
                );
            if resetting {
                if self.text.generation(route.request.attachment).is_some() {
                    self.release_view();
                    anyhow::bail!("remote text cleanup remains pending before keyboard reset");
                }
                let previous_lease = self.state.snapshot().lease;
                self.state
                    .claim_control(route.connection, route.request.attachment)?;
                route.claimed_lease = previous_lease != self.state.snapshot().lease;
            } else {
                self.state
                    .require_control(route.connection, route.request.attachment)?;
            }
            let active = self
                .active
                .as_ref()
                .context("attachment retired during validation")?;
            let ViewResources::Desktop(view) = &active.view else {
                anyhow::bail!("desktop view is required");
            };
            let point = |mapping_id: u64, point: [i32; 2]| -> Result<wire::PresentedPoint> {
                let (_, screen) = view.stream.pointer(mapping_id, point)?;
                Ok(wire::PresentedPoint { mapping_id, screen })
            };
            let command = match &route.request.command {
                InputCommand::Keyboard { sequence, events } => wire::InputOp::Keyboard {
                    sequence: *sequence,
                    events: events
                        .iter()
                        .cloned()
                        .map(|e| {
                            let native: anyremote_input::KeyboardEvent = e.into();
                            wire::KeyboardEvent::from(&native)
                        })
                        .collect(),
                },
                InputCommand::BeginClick {
                    sequence,
                    epoch,
                    mapping_id,
                    point: coordinate,
                    button,
                } => wire::InputOp::BeginClick {
                    sequence: *sequence,
                    epoch: *epoch,
                    point: point(*mapping_id, *coordinate)?,
                    button: anyremote_input::Button::from(*button).into(),
                },
                InputCommand::PointerMove {
                    epoch,
                    mapping_id,
                    point: coordinate,
                } => wire::InputOp::Move {
                    epoch: *epoch,
                    point: point(*mapping_id, *coordinate)?,
                },
                InputCommand::Button {
                    epoch,
                    mapping_id,
                    point: coordinate,
                    button,
                    down,
                } => wire::InputOp::Button {
                    epoch: *epoch,
                    point: if *down {
                        point(*mapping_id, *coordinate)?
                    } else {
                        wire::PresentedPoint {
                            mapping_id: *mapping_id,
                            screen: [0, 0],
                        }
                    },
                    button: anyremote_input::Button::from(*button).into(),
                    down: *down,
                },
                InputCommand::Wheel {
                    epoch,
                    mapping_id,
                    point: coordinate,
                    delta,
                    horizontal,
                } => wire::InputOp::Wheel {
                    epoch: *epoch,
                    point: point(*mapping_id, *coordinate)?,
                    delta: *delta,
                    horizontal: *horizontal,
                },
                InputCommand::BeginPointer {
                    sequence,
                    epoch,
                    mapping_id,
                    device,
                    contacts,
                } => {
                    let mapped = map_broker_pointer_contacts(&view.stream, *mapping_id, contacts)?;
                    wire::InputOp::BeginPointer {
                        sequence: *sequence,
                        epoch: *epoch,
                        mapping_id: *mapping_id,
                        device: match device {
                            anyremote_session::PointerDevice::Touch => wire::PointerDevice::Touch,
                            anyremote_session::PointerDevice::Pen => wire::PointerDevice::Pen,
                        },
                        contacts: mapped,
                    }
                }
                InputCommand::PointerFrame {
                    epoch,
                    mapping_id,
                    device,
                    contacts,
                } => {
                    let mapped = map_broker_pointer_contacts(&view.stream, *mapping_id, contacts)?;
                    wire::InputOp::PointerFrame {
                        epoch: *epoch,
                        mapping_id: *mapping_id,
                        device: match device {
                            anyremote_session::PointerDevice::Touch => wire::PointerDevice::Touch,
                            anyremote_session::PointerDevice::Pen => wire::PointerDevice::Pen,
                        },
                        contacts: mapped,
                    }
                }
                InputCommand::Release
                | InputCommand::Text { .. }
                | InputCommand::Hover { .. }
                | InputCommand::HoverWheel { .. } => {
                    unreachable!("separately dispatched")
                }
            };
            route.activity = match &route.request.command {
                InputCommand::Keyboard { events, .. } => events
                    .iter()
                    .any(|e| matches!(e, anyremote_session::KeyboardEvent::KeyEvent { .. })),
                InputCommand::Button { button, down, .. } => {
                    active.view.owns_button((*button).into()) != *down
                }
                _ => true,
            };
            broker
                .borrow_mut()
                .input(binding_id, command)
                .map(Dispatch::Pending)
        })();
        match result {
            Ok(Dispatch::Pending(operation)) => {
                self.broker_work = Some(Work::Input { operation, route })
            }
            Ok(Dispatch::Released(cleanup)) => self.finish_broker_release(route, cleanup),
            Err(error) => self.finish_broker_input(
                route,
                None,
                InputOutcome::Rejected {
                    error: Self::failure(ErrorCode::InputRejected, error),
                },
                None,
                None,
            ),
        }
    }

    fn finish_broker_release(&mut self, route: Request, cleanup: CleanupResult) {
        let state = self
            .active
            .as_ref()
            .and_then(ActiveAttachment::input_snapshot);
        let accepted = matches!(cleanup, CleanupResult::Complete) && state.is_some();
        let reported = state
            .as_ref()
            .filter(|s| !s.keyboard.synchronized)
            .map(|_| cleanup);
        let outcome = if accepted {
            InputOutcome::Accepted
        } else {
            InputOutcome::Rejected {
                error: Self::failure(
                    ErrorCode::CleanupPending,
                    "input helper cleanup remains pending",
                ),
            }
        };
        self.finish_broker_input(route, None, outcome, state, reported);
    }

    pub(super) fn reject_broker_queue(&mut self, attachment: u64) {
        for route in self.broker_queue.retire(attachment) {
            self.finish_broker_input(
                route,
                None,
                InputOutcome::Rejected {
                    error: Self::failure(
                        ErrorCode::InputRejected,
                        "attachment retired before input dispatch",
                    ),
                },
                None,
                None,
            );
        }
    }

    fn finish_broker_input(
        &mut self,
        route: Request,
        sequence: Option<u64>,
        outcome: InputOutcome,
        state: Option<InputSnapshot>,
        cleanup: Option<CleanupResult>,
    ) {
        let activity = route.activity && matches!(outcome, InputOutcome::Accepted);
        let connection = route.connection;
        let claimed_lease = route.claimed_lease;
        let attachment = route.request.attachment;
        self.input_event(
            connection,
            route.terminal(sequence, outcome, state, cleanup),
        );
        if activity {
            self.record_user_activity();
            self.cursor.mark_dirty(Instant::now());
        }
        // Only this request's new claim is unpublished. Release/retirement
        // publish their own transitions, even if they displace this route.
        if claimed_lease && self.state.snapshot().lease == (LeaseState::Held { attachment }) {
            self.lease_changed();
        }
    }

    pub(super) fn poll_broker(&mut self) {
        let Some(broker) = self.input_broker.clone() else {
            return;
        };
        let events = broker.borrow_mut().poll();
        if !events.is_empty() && matches!(self.state.snapshot().lease, LeaseState::Releasing { .. })
        {
            // Adopt the observed cleanup before replying to Release or
            // dispatching a queued reset that may now reclaim the lease.
            self.poll_cleanup(false);
        }
        for event in events {
            match event {
                BrokerEvent::Completed {
                    op_id,
                    outcome,
                    status,
                } => {
                    if self
                        .broker_work
                        .as_ref()
                        .is_some_and(|work| work.operation() == op_id)
                    {
                        let work = self.broker_work.take().expect("matching operation");
                        match work {
                            Work::Bind { .. } => self.complete_broker_bind(work, outcome, *status),
                            Work::Input { route, .. }
                                if matches!(route.request.command, InputCommand::Release) =>
                            {
                                // The drained helper status may be newer than this
                                // completion, and native cleanup alone excludes text.
                                let cleanup = self.poll_cleanup(false);
                                self.finish_broker_release(route, cleanup);
                            }
                            Work::Input { route, .. } => {
                                let completion = completed_input(outcome, *status);
                                self.finish_broker_input(
                                    route,
                                    completion.sequence,
                                    completion.outcome,
                                    completion.state,
                                    completion.cleanup,
                                );
                                if completion.needs_release {
                                    self.release_view();
                                }
                            }
                        }
                    }
                }
                BrokerEvent::Unknown { op_id, error } => {
                    if self
                        .broker_work
                        .as_ref()
                        .is_some_and(|work| work.operation() == op_id)
                    {
                        match self.broker_work.take().expect("matching operation") {
                            Work::Input { route, .. } => self.finish_broker_input(route, None, InputOutcome::Rejected {
                                error: Self::failure(ErrorCode::InputRejected, format!("{error}; input may have been applied and will not be replayed")),
                            }, None, None),
                            Work::Bind { connection, request, .. } => self.broker_control_error(connection, request, &error),
                        }
                    }
                }
                BrokerEvent::Changed | BrokerEvent::Fault => {}
            }
            self.retire_broker_if_needed();
        }
        while !broker.borrow().busy() && self.broker_work.is_none() {
            let Some(route) = self.broker_queue.pop_front() else {
                break;
            };
            self.dispatch_broker_input(route);
        }
        if let Some(wait) = self.broker_attach_wait.take() {
            if broker.borrow().switch_ready() {
                if let Err(error) = self.control(wait.connection, &wait.request) {
                    self.control_event(
                        wait.connection,
                        ServerEvent::Error {
                            request_id: wait.request.id,
                            attachment: None,
                            error: Self::failure(control_error_code(&error), error),
                        },
                    );
                }
            } else if broker.borrow().failure().is_some() || Instant::now() >= wait.deadline {
                self.control_event(
                    wait.connection,
                    ServerEvent::Error {
                        request_id: wait.request.id,
                        attachment: None,
                        error: Self::failure(
                            ErrorCode::CleanupPending,
                            "prior input helper retirement is unconfirmed",
                        ),
                    },
                );
            } else {
                self.broker_attach_wait = Some(wait);
            }
        }
    }

    fn complete_broker_bind(&mut self, work: Work, outcome: wire::Outcome, status: wire::Status) {
        let Work::Bind {
            connection,
            request,
            attempt,
            generation,
            target,
            snapshot,
            cancelled,
            ..
        } = work
        else {
            unreachable!()
        };
        let binding = status
            .binding
            .as_ref()
            .filter(|b| b.attempt.attempt_id == attempt);
        let result = (|| -> Result<Attachment> {
            let wire::Outcome::Accepted {
                value: wire::Value::Bound { binding_id },
            } = outcome
            else {
                anyhow::bail!("input helper rejected desktop binding: {outcome:?}");
            };
            ensure!(
                !cancelled && self.clients.contains_key(&connection) && self.active.is_none(),
                "binding requester retired"
            );
            ensure!(
                self.authority.allowed() && self.authority.info().generation == generation,
                "authority changed during broker bind"
            );
            let bound = binding.context("binding result lacks native state")?;
            ensure!(
                bound.binding_id == binding_id
                    && bound.phase == wire::BindingPhase::Bound
                    && status.run == wire::RunPhase::Allowed,
                "binding retired before attachment commit"
            );
            ensure!(
                MonitorSpec::from_snapshot(&target.snapshot()?)
                    == MonitorSpec::from_snapshot(&snapshot),
                "display changed during broker bind"
            );
            let identity = self.state.attach(
                connection,
                ViewTarget::Desktop {
                    display_id: target.id().value(),
                },
            )?;
            let prepared = (|| -> Result<_> {
                let input = InputBroker::controller(
                    self.input_broker.as_ref().expect("broker exists"),
                    binding_id,
                )?;
                let stream = DesktopStream::new(
                    identity.clone(),
                    &target,
                    self.worker.clone(),
                    self.diagnostics,
                )?;
                Ok((input, stream))
            })();
            let (input, stream) = match prepared {
                Ok(value) => value,
                Err(error) => {
                    self.state.detach(connection, identity.id)?;
                    return Err(error);
                }
            };
            self.active = Some(ActiveAttachment {
                identity: identity.clone(),
                view: ViewResources::Desktop(Box::new(DesktopView {
                    target,
                    input: DesktopInputOwner::Broker(input),
                    stream,
                })),
            });
            self.media_routes.bind(identity.id, &self.worker)?;
            Ok(identity)
        })();
        self.sync_text_profile_lease();
        match result {
            Ok(identity) => self.control_event(
                connection,
                ServerEvent::Attached {
                    request_id: request,
                    attachment: identity,
                    view: ViewInfo::Desktop(super::desktop_integration::info(&snapshot)),
                    selected: true,
                },
            ),
            Err(error) => {
                if let Some(binding) = binding
                    && let Some(broker) = &self.input_broker
                {
                    let _ = broker.borrow_mut().release(binding.binding_id, true);
                }
                self.broker_control_error(connection, request, &format!("{error:#}"));
            }
        }
    }

    fn broker_control_error(&mut self, connection: u64, request: RequestId, message: &str) {
        self.control_event(
            connection,
            ServerEvent::Error {
                request_id: request,
                attachment: None,
                error: Self::failure(ErrorCode::Platform, message),
            },
        );
    }

    fn retire_broker_if_needed(&mut self) {
        let Some(active) = &self.active else {
            return;
        };
        let Some(input) = active.broker_input() else {
            return;
        };
        let retire = self.input_broker.as_ref().is_some_and(|broker| {
            let broker = broker.borrow();
            broker.failure().is_some() || broker.retiring(input.id())
        });
        if retire {
            self.retire_unsolicited(RetirementReason::Failure(Self::failure(
                ErrorCode::CleanupPending,
                "input helper binding retired; native cleanup remains independently tracked",
            )));
        }
    }

    pub(super) fn broker_cleanup(&self) -> CleanupResult {
        let Some(broker) = &self.input_broker else {
            return CleanupResult::Complete;
        };
        let broker = broker.borrow();
        if let Some(status) = broker.status()
            && !broker.switch_ready()
        {
            return broker.cleanup(status.binding_id);
        }
        if broker.busy() {
            input_broker::pending("input helper binding operation remains pending")
        } else {
            CleanupResult::Complete
        }
    }

    pub(super) fn broker_notice(&self) -> u64 {
        self.input_broker
            .as_ref()
            .map_or(0, |broker| broker.borrow().notice_seq())
    }
}

fn map_broker_pointer_contacts(
    stream: &crate::desktop_stream::DesktopStream,
    mapping_id: u64,
    contacts: &[anyremote_session::PointerContact],
) -> Result<Vec<wire::PointerContact>> {
    contacts
        .iter()
        .map(|contact| {
            let require_inside = matches!(
                contact.phase,
                anyremote_session::PointerPhase::Down | anyremote_session::PointerPhase::Hover
            );
            let (_, screen) = stream.pointer_contact(mapping_id, contact.point, require_inside)?;
            Ok(wire::PointerContact {
                id: contact.id,
                phase: match contact.phase {
                    anyremote_session::PointerPhase::Hover => wire::PointerPhase::Hover,
                    anyremote_session::PointerPhase::Down => wire::PointerPhase::Down,
                    anyremote_session::PointerPhase::Update => wire::PointerPhase::Update,
                    anyremote_session::PointerPhase::Up => wire::PointerPhase::Up,
                    anyremote_session::PointerPhase::Cancel => wire::PointerPhase::Cancel,
                },
                screen,
                contact_size: contact.contact_size,
                pressure: contact.pressure,
                tilt: contact.tilt,
                rotation: contact.rotation,
                pen_flags: contact.pen_flags,
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "high_input/tests.rs"]
mod tests;
