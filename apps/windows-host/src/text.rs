//! One authorized remote text lease. The native adapter owns every blocking
//! TSF operation; this module only queues work and correlates bounded events.
use anyremote_session::{
    Attachment, CleanupResult, ErrorCode, Failure as SessionFailure, RequestId, ServerEvent,
    TextCommand,
};
use anyremote_text::{Context, Failure, FailureKind, Reply};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use anyremote_windows_text::{Cleanup, Event, Options, Session, TransientProfileLease};
use std::{path::PathBuf, time::Duration};
use windows::Win32::Foundation::HANDLE;

const TEXT_DEADLINE: Duration = Duration::from_secs(3);

pub(crate) struct Output {
    pub connection: u64,
    pub event: ServerEvent,
}

#[derive(Debug)]
enum Pending {
    Open(RequestId),
    /// The optional service declined Open. No text operation was admitted.
    /// Only the worker's terminal cleanup decides if keyboard input can continue.
    OpenUnavailable(RequestId, Failure),
    Operation(RequestId),
}

impl Pending {
    fn id(&self) -> RequestId {
        match self {
            Self::Open(id) | Self::OpenUnavailable(id, _) | Self::Operation(id) => *id,
        }
    }
}

struct Completion {
    request: RequestId,
    outcome: Result<Reply, Failure>,
    cleanup: Option<CleanupResult>,
}

#[derive(Default)]
struct Transition {
    replies: Vec<Completion>,
    context: Option<(Context, Option<WindowSnapshot>)>,
    cleanup: Option<CleanupResult>,
    revoke: bool,
    focus_lost_only: bool,
    released: bool,
}

/// The protocol lifecycle is independent of HWND validity. Only the native
/// adapter can prove a composition/profile no longer belongs to this lease.
struct Lifecycle {
    pending: Option<Pending>,
    close_request: Option<RequestId>,
    close_started_at: Option<std::time::Instant>,
    closing: bool,
    closing_announced: bool,
    failed: Option<Failure>,
    ended: bool,
}

impl Lifecycle {
    fn opening(request: RequestId) -> Self {
        Self {
            pending: Some(Pending::Open(request)),
            close_request: None,
            close_started_at: None,
            closing: false,
            closing_announced: false,
            failed: None,
            ended: false,
        }
    }

    fn cleanup(&self) -> CleanupResult {
        if let Some(error) = &self.failed {
            failed_cleanup(Some(error))
        } else {
            pending_cleanup()
        }
    }

    fn begin_close(&mut self, request: RequestId) -> Result<(), Failure> {
        // Closed(Pending) is terminal for the worker. Accepting another Close
        // here would promise a reply that can never arrive.
        if self.failed.is_some() || self.ended {
            return Err(failure(
                FailureKind::CleanupPending,
                "native text cleanup remains unconfirmed",
            ));
        }
        if self.close_request.is_some() {
            return Err(failure(FailureKind::Busy, "text close is already pending"));
        }
        self.close_request = Some(request);
        self.close_started_at
            .get_or_insert_with(std::time::Instant::now);
        self.closing = true;
        Ok(())
    }

    fn fail(&mut self, error: Failure, transition: &mut Transition) {
        if self.failed.is_some() {
            return;
        }
        let idle_focus_lost = error.kind == FailureKind::FocusLost
            && !matches!(self.pending, Some(Pending::Operation(_)));
        self.failed = Some(error.clone());
        self.closing = true;
        self.closing_announced = true;
        transition.revoke = true;
        transition.focus_lost_only = idle_focus_lost;
        let cleanup = failed_cleanup(Some(&error));
        transition.cleanup = Some(cleanup.clone());
        if let Some(pending) = self.pending.take() {
            transition.replies.push(Completion {
                request: pending.id(),
                outcome: Err(error),
                cleanup: Some(cleanup.clone()),
            });
        }
        if let Some(request) = self.close_request.take() {
            transition.replies.push(Completion {
                request,
                outcome: Err(failure(
                    FailureKind::CleanupPending,
                    "text service failed during cleanup",
                )),
                cleanup: Some(cleanup),
            });
        }
    }

    fn receive(&mut self, event: Event) -> Transition {
        let mut transition = Transition::default();
        if self.ended
            && !matches!(
                event,
                Event::Closed {
                    cleanup: Cleanup::Complete
                }
            )
        {
            return transition;
        }
        match event {
            Event::Ready { context, geometry } => {
                if matches!(self.pending, Some(Pending::Open(_))) {
                    let pending = self.pending.take().expect("open request checked");
                    let outcome = if self.closing {
                        Err(failure(FailureKind::Cancelled, "text open was revoked"))
                    } else {
                        Ok(Reply::accepted(context.clone()))
                    };
                    transition.replies.push(Completion {
                        request: pending.id(),
                        outcome,
                        cleanup: None,
                    });
                }
                if !self.closing {
                    transition.context = Some((context, geometry));
                }
            }
            Event::Context { context, geometry } => {
                if !self.closing {
                    transition.context = Some((context, geometry));
                }
            }
            Event::Completed {
                request,
                reply,
                geometry,
            } => {
                if !matches!(&self.pending, Some(Pending::Operation(id)) if id.get() == request) {
                    return transition;
                }
                let pending = self.pending.take().expect("matching request");
                let uncertain = reply
                    .failure
                    .as_ref()
                    .filter(|error| {
                        matches!(
                            error.kind,
                            FailureKind::OutcomeUnknown | FailureKind::CleanupPending
                        )
                    })
                    .cloned();
                let context = reply.context.clone();
                transition.replies.push(Completion {
                    request: pending.id(),
                    outcome: Ok(reply),
                    cleanup: uncertain.as_ref().map(|error| failed_cleanup(Some(error))),
                });
                if let Some(error) = uncertain {
                    self.fail(error, &mut transition);
                }
                if !self.closing {
                    transition.context = Some((context, geometry));
                }
            }
            Event::Failed { failure, .. } => {
                if let Some(Pending::Open(id)) = self.pending
                    && !self.closing
                    && failure.kind == FailureKind::Unavailable
                {
                    self.pending = Some(Pending::OpenUnavailable(id, failure));
                    self.closing = true;
                } else {
                    self.fail(failure, &mut transition);
                }
            }
            Event::Closed { cleanup } => {
                let complete = cleanup == Cleanup::Complete;
                let cleanup = if complete {
                    CleanupResult::Complete
                } else {
                    failed_cleanup(self.failed.as_ref())
                };
                self.closing = true;
                self.closing_announced = true;
                self.ended = true;
                if !complete && self.failed.is_none() {
                    self.failed = Some(failure(
                        FailureKind::CleanupPending,
                        "native text cleanup is unconfirmed",
                    ));
                    transition.revoke = true;
                    transition.focus_lost_only = false;
                }
                if let Some(pending) = self.pending.take() {
                    let request = pending.id();
                    // Cleanup can be proven even when an edit's result is unknown.
                    // The keyboard lease still needs revocation in that case.
                    if matches!(pending, Pending::Operation(_)) {
                        transition.revoke = true;
                        transition.focus_lost_only = false;
                    }
                    let error = match pending {
                        Pending::Open(_) => {
                            failure(FailureKind::Cancelled, "text open was revoked")
                        }
                        Pending::OpenUnavailable(_, error) => error,
                        Pending::Operation(_) => failure(
                            FailureKind::OutcomeUnknown,
                            "text lease ended without the operation's terminal result; do not replay",
                        ),
                    };
                    transition.replies.push(Completion {
                        request,
                        outcome: Err(error),
                        cleanup: Some(cleanup.clone()),
                    });
                }
                if let Some(request) = self.close_request.take() {
                    let outcome = if complete {
                        Ok(Reply::default())
                    } else {
                        Err(failure(
                            FailureKind::CleanupPending,
                            "native text cleanup is unconfirmed",
                        ))
                    };
                    transition.replies.push(Completion {
                        request,
                        outcome,
                        cleanup: Some(cleanup.clone()),
                    });
                }
                transition.cleanup = Some(cleanup);
                transition.released = complete;
            }
        }
        transition
    }
}

struct Lease {
    identity: Attachment,
    generation: u64,
    keyboard_epoch: u64,
    layout_revision: u64,
    last_observed_revisions: (u64, u64, u64),
    target: TrackedWindow,
    session: Session,
    lifecycle: Lifecycle,
}

#[derive(Default)]
pub(crate) struct Poll {
    pub outputs: Vec<Output>,
    pub released: Option<Attachment>,
    pub revoke_control: Option<Attachment>,
    pub revoke_focus_lost_only: bool,
}

impl Poll {
    fn observe(&mut self, identity: &Attachment, transition: &Transition) {
        if transition.revoke {
            let first = self.revoke_control.is_none();
            self.revoke_control = Some(identity.clone());
            if first {
                self.revoke_focus_lost_only = transition.focus_lost_only;
            } else {
                self.revoke_focus_lost_only &= transition.focus_lost_only;
            }
        }
        if transition.released {
            self.released = Some(identity.clone());
        }
    }
}
pub(crate) struct TextHost {
    installation: Option<PathBuf>,
    next_generation: u64,
    lease: Option<Lease>,
    // Declared after `lease` so active TSF sessions finish restoring before the
    // transient TIP profile is disabled on drop.
    profile_lease: Option<TransientProfileLease>,
    #[cfg(test)]
    cleanup_observation: Option<(u64, CleanupResult)>,
}

pub(crate) fn failure(kind: FailureKind, detail: impl Into<String>) -> Failure {
    Failure::new(kind, detail)
}

fn native_failure(error: anyremote_windows_text::Error) -> Failure {
    use anyremote_windows_text::Error;
    let kind = match &error {
        Error::Closed => FailureKind::StaleContext,
        Error::QueueFull => FailureKind::Busy,
        Error::InvalidRequest(error) => (*error).into(),
        Error::InvalidTarget(_) => FailureKind::InvalidRequest,
        Error::Native { source, .. } => FailureKind::Native {
            hresult: Some(source.code().0),
        },
        Error::Io { .. } => FailureKind::Unavailable,
    };
    failure(kind, error.to_string())
}

pub(crate) fn control_failure(error: anyremote_windows_control::Error) -> Failure {
    use anyremote_windows_control::Error;
    let kind = match &error {
        Error::Closed | Error::StaleTarget | Error::StaleGeometry | Error::StaleInput => {
            FailureKind::StaleContext
        }
        Error::NotForeground | Error::WrongDesktop => FailureKind::FocusLost,
        Error::ControllerBusy | Error::ForeignInput(_) | Error::StateChanged => FailureKind::Busy,
        Error::CleanupPending => FailureKind::CleanupPending,
        Error::InvalidTarget(_) | Error::OutsideTarget => FailureKind::InvalidRequest,
        Error::Native { source, .. } => FailureKind::Native {
            hresult: Some(source.code().0),
        },
        _ => FailureKind::Unavailable,
    };
    failure(kind, error.to_string())
}

pub(crate) fn platform_failure(error: anyhow::Error) -> Failure {
    if error.is::<anyremote_windows_control::Error>() {
        return control_failure(error.downcast().expect("checked native error type"));
    }
    let kind =
        error
            .downcast_ref::<windows::core::Error>()
            .map_or(FailureKind::Unavailable, |source| FailureKind::Native {
                hresult: Some(source.code().0),
            });
    failure(kind, format!("{error:#}"))
}

pub(crate) fn pending_cleanup() -> CleanupResult {
    CleanupResult::Pending {
        error: SessionFailure {
            code: ErrorCode::TextCleanupInProgress,
            message: "remote text lease has not confirmed cleanup".into(),
        },
    }
}

fn failed_cleanup(failure: Option<&Failure>) -> CleanupResult {
    // Pushes have no correlated text reply. Keep the original typed cause's
    // diagnostic here too, with HRESULT first so truncation cannot hide it.
    // Classification remains CleanupPending; no policy reads this string.
    let mut message = match failure {
        Some(Failure {
            kind: FailureKind::Native {
                hresult: Some(code),
            },
            message,
        }) => {
            format!("native text failure (0x{:08X}): {message}", *code as u32)
        }
        Some(failure) => format!("remote text {:?}: {}", failure.kind, failure.message),
        None => "remote text cleanup failed or its native outcome is unknown".into(),
    };
    if message.len() > 4096 {
        let mut end = 4096;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    CleanupResult::Pending {
        error: SessionFailure {
            code: ErrorCode::CleanupPending,
            message,
        },
    }
}

impl TextHost {
    pub fn new(installation: Option<PathBuf>) -> Self {
        if installation.as_ref().is_some_and(|dll| dll.is_file()) {
            // Clean up any stale enabled flag left behind in HKCU if a prior
            // host process terminated while a client was connected.
            TransientProfileLease::disable_all_for_current_user();
        }
        Self {
            installation,
            next_generation: 1,
            lease: None,
            profile_lease: None,
            #[cfg(test)]
            cleanup_observation: None,
        }
    }

    pub fn has_lease(&self) -> bool {
        self.lease.is_some()
    }

    /// Proactively warm the session-scoped transient TSF TIP profile when a
    /// client connects in window mode so `ctfmon.exe` propagates the enabled
    /// profile across already-running applications before the first
    /// `TextCommand::Open`.
    pub fn acquire_profile_lease(&mut self) {
        if self.profile_lease.is_none()
            && self.installation.as_ref().is_some_and(|dll| dll.is_file())
        {
            self.profile_lease = Some(TransientProfileLease::acquire_for_thread(0));
        }
    }

    pub fn release_profile_lease(&mut self) {
        if self.lease.is_none() {
            let had_lease = self.profile_lease.take().is_some();
            if !had_lease && self.installation.as_ref().is_some_and(|dll| dll.is_file()) {
                TransientProfileLease::disable_all_for_current_user();
            }
        }
    }

    pub fn event(&self) -> Option<HANDLE> {
        self.lease.as_ref().map(|lease| lease.session.event())
    }

    pub fn generation(&self, attachment: u64) -> Option<u64> {
        self.lease
            .as_ref()
            .filter(|lease| lease.identity.id == attachment)
            .map(|lease| lease.generation)
    }

    pub fn target(&self) -> Option<&TrackedWindow> {
        self.lease.as_ref().map(|lease| &lease.target)
    }

    pub fn matches_layout(&self, snapshot: &WindowSnapshot) -> bool {
        self.lease.as_ref().is_some_and(|lease| {
            lease.target.id() == snapshot.id && lease.layout_revision == snapshot.layout_revision
        })
    }

    pub fn closing(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.lifecycle.closing)
    }

    /// Identify the lease whose asynchronous close can finish a waiting view switch.
    pub fn closing_generation(&self, attachment: u64) -> Option<u64> {
        #[cfg(test)]
        if let Some((owner, CleanupResult::Pending { error })) = &self.cleanup_observation
            && *owner == attachment
            && error.code == ErrorCode::TextCleanupInProgress
        {
            return Some(1);
        }
        self.lease
            .as_ref()
            .filter(|lease| lease.identity.id == attachment && lease.lifecycle.closing)
            .map(|lease| lease.generation)
    }

    pub fn stage_name(&self, attachment: u64) -> Option<&'static str> {
        self.lease
            .as_ref()
            .filter(|lease| lease.identity.id == attachment)
            .map(|lease| lease.session.stage_name())
    }

    pub fn active_stage_name(&self) -> Option<&'static str> {
        self.lease.as_ref().map(|lease| lease.session.stage_name())
    }

    pub fn owner(&self) -> Option<&Attachment> {
        self.lease.as_ref().map(|lease| &lease.identity)
    }

    pub fn open(
        &mut self,
        identity: Attachment,
        epoch: u64,
        target: TrackedWindow,
        request: RequestId,
    ) -> Result<(), Failure> {
        if self.lease.is_some() {
            return Err(failure(
                FailureKind::Busy,
                "close the existing text lease and wait for its cleanup",
            ));
        }
        let generation = self.next_generation;
        self.next_generation = generation
            .checked_add(1)
            .ok_or_else(|| failure(FailureKind::Unavailable, "text generation exhausted"))?;
        let snapshot = target.snapshot_settled().map_err(control_failure)?;
        let layout_revision = snapshot.layout_revision;
        let session = match self.installation.clone() {
            Some(dll) => {
                if self.profile_lease.is_none() {
                    self.profile_lease = Some(TransientProfileLease::acquire_for_thread(
                        snapshot.thread_id,
                    ));
                }
                Session::open(
                    target.clone(),
                    Options {
                        tip_dll: dll,
                        deadline: TEXT_DEADLINE,
                    },
                )
                .map_err(native_failure)?
            }
            None => Session::open_unicode_fallback(target.clone(), TEXT_DEADLINE)
                .map_err(native_failure)?,
        };
        self.lease = Some(Lease {
            identity,
            generation,
            keyboard_epoch: epoch,
            layout_revision,
            last_observed_revisions: observed_revisions(&snapshot),
            target,
            session,
            lifecycle: Lifecycle::opening(request),
        });
        Ok(())
    }

    pub fn command(
        &mut self,
        attachment: u64,
        epoch: u64,
        request: RequestId,
        command: &TextCommand,
    ) -> Result<(), Failure> {
        let generation = match command {
            TextCommand::Snapshot { generation }
            | TextCommand::Apply { generation, .. }
            | TextCommand::Close { generation } => *generation,
            TextCommand::OpenDesktop { .. } => {
                return Err(failure(
                    FailureKind::Unavailable,
                    "desktop text is unavailable",
                ));
            }
            TextCommand::Open { .. } => {
                return Err(failure(FailureKind::Busy, "text lease already exists"));
            }
        };
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.identity.id == attachment)
            .ok_or_else(|| failure(FailureKind::StaleContext, "text lease is not active"))?;
        if generation != lease.generation {
            return Err(failure(
                FailureKind::StaleContext,
                "text generation is retired",
            ));
        }
        if matches!(command, TextCommand::Close { .. }) {
            crate::diagnostic!(
                "text lease close requested: attachment={} generation={} stage={}",
                attachment,
                generation,
                lease.session.stage_name()
            );
            lease.lifecycle.begin_close(request)?;
            lease.session.close();
            return Ok(());
        }
        if lease.lifecycle.closing || lease.lifecycle.failed.is_some() {
            return Err(failure(
                FailureKind::CleanupPending,
                "text lease is being retired",
            ));
        }
        if lease.keyboard_epoch != epoch {
            return Err(failure(
                FailureKind::StaleContext,
                "keyboard ownership changed; open a fresh text lease",
            ));
        }
        if lease.lifecycle.pending.is_some() {
            return Err(failure(
                FailureKind::Busy,
                "one text operation is already in flight",
            ));
        }
        let operation = match command {
            TextCommand::Snapshot { .. } => anyremote_text::Operation::Snapshot,
            TextCommand::Apply { operation, .. } => operation.clone(),
            _ => unreachable!(),
        };
        lease
            .session
            .submit(request.get(), operation)
            .map_err(native_failure)?;
        lease.lifecycle.pending = Some(Pending::Operation(request));
        Ok(())
    }

    /// Revocation is an immediate signal, not a TSF wait. Keep the lease until
    /// the adapter proves native cleanup, even after its view has disappeared.
    pub fn revoke(&mut self, attachment: u64) -> CleanupResult {
        #[cfg(test)]
        if self.lease.is_none()
            && self
                .cleanup_observation
                .as_ref()
                .is_some_and(|(owner, _)| *owner == attachment)
        {
            return self.cleanup(attachment);
        }
        let Some(lease) = self
            .lease
            .as_mut()
            .filter(|lease| lease.identity.id == attachment)
        else {
            return CleanupResult::Complete;
        };
        if !lease.lifecycle.closing {
            lease.lifecycle.closing = true;
            lease.session.revoke();
        }
        lease.lifecycle.cleanup()
    }

    pub fn cleanup(&self, attachment: u64) -> CleanupResult {
        #[cfg(test)]
        if let Some((owner, result)) = &self.cleanup_observation
            && *owner == attachment
        {
            return result.clone();
        }
        match self
            .lease
            .as_ref()
            .filter(|lease| lease.identity.id == attachment)
        {
            Some(lease) => lease.lifecycle.cleanup(),
            None => CleanupResult::Complete,
        }
    }

    /// Substitute only the external native adapter's cleanup observation. Runtime
    /// tests still exercise its actual lease/publication paths without starting TSF.
    #[cfg(test)]
    pub(crate) fn set_cleanup_observation_for_test(
        &mut self,
        attachment: u64,
        result: CleanupResult,
    ) {
        self.cleanup_observation = Some((attachment, result));
    }

    pub fn refresh(&self) {
        if let Some(lease) = &self.lease
            && !lease.lifecycle.closing
        {
            let _ = lease.session.refresh();
        }
    }

    /// Schedule a coalesced background TSF/UIA refresh only when the target
    /// window's own revisions actually changed, avoiding redundant cross-process
    /// probes on unrelated desktop WinEvents.
    pub fn refresh_if_observed_changed(&mut self, snapshot: &WindowSnapshot) -> bool {
        let Some(lease) = &mut self.lease else {
            return false;
        };
        if lease.lifecycle.closing || lease.target.id() != snapshot.id {
            return false;
        }
        let next = observed_revisions(snapshot);
        if lease.last_observed_revisions == next {
            return false;
        }
        lease.last_observed_revisions = next;
        let _ = lease.session.refresh();
        true
    }

    /// At most one pending operation plus a coalesced context lives in the
    /// adapter. Draining never waits for a native thread or a remote edit lock.
    pub fn poll(&mut self) -> Poll {
        let mut poll = Poll::default();
        let Some(lease) = &mut self.lease else {
            return poll;
        };
        if lease.lifecycle.closing && !lease.lifecycle.closing_announced {
            lease.lifecycle.closing_announced = true;
            poll.outputs
                .push(Self::state(lease, lease.lifecycle.cleanup()));
        }
        for _ in 0..64 {
            let event = match lease.session.try_recv() {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(error) => Event::Failed {
                    failure: failure(FailureKind::OutcomeUnknown, error.to_string()),
                    detail: "native event stream failed".into(),
                },
            };
            match &event {
                Event::Ready { context, geometry } => {
                    crate::diagnostic!(
                        "text lease ready: attachment={} supported={} can_insert={} sensitive={} read_only={} caret={:?} win={:?} detail={}",
                        lease.identity.id,
                        context.supported,
                        context.can_insert,
                        context.sensitive,
                        context.read_only,
                        context.caret,
                        geometry.as_ref().map(|g| g.window),
                        context.detail
                    );
                }
                Event::Failed { failure, detail } => {
                    crate::diagnostic!(
                        "text lease failed: attachment={} kind={:?} detail={detail}",
                        lease.identity.id,
                        failure.kind
                    );
                }
                Event::Closed { cleanup } => {
                    let elapsed_ms = lease
                        .lifecycle
                        .close_started_at
                        .map_or(0, |started| started.elapsed().as_millis());
                    if elapsed_ms >= 50 || *cleanup != Cleanup::Complete {
                        crate::diagnostic!(
                            "text lease closed: attachment={} generation={} elapsed_ms={} cleanup={:?} stage={}",
                            lease.identity.id,
                            lease.generation,
                            elapsed_ms,
                            cleanup,
                            lease.session.stage_name()
                        );
                    }
                }
                _ => {}
            }
            let transition = lease.lifecycle.receive(event);
            poll.observe(&lease.identity, &transition);
            if transition.revoke {
                lease.session.revoke();
                // Retain this edge even if Closed(Complete) follows in the same
                // drain; clearing the text object must not hide the failure
                // from joint keyboard/lease cleanup.
            }
            for reply in transition.replies {
                poll.outputs.push(Self::reply(
                    lease,
                    reply.request,
                    reply.outcome,
                    reply.cleanup,
                ));
            }
            if let Some((context, geometry)) = transition.context {
                Self::context(lease, context, geometry, &mut poll.outputs);
            }
            if let Some(cleanup) = transition.cleanup {
                poll.outputs.push(Self::state(lease, cleanup));
            }
            if transition.released {
                break;
            }
            if lease.lifecycle.ended {
                break;
            }
        }
        // HWND destruction, tracker failure and handle reuse say nothing about
        // an edit context or installed profile still owned by the live process.
        // Only Closed(Complete), proven by the native adapter, removes this lease.
        if poll.released.is_some() {
            self.lease.take();
        }
        poll
    }

    fn state(lease: &Lease, cleanup: CleanupResult) -> Output {
        Output {
            connection: lease.identity.connection_id,
            event: ServerEvent::TextState {
                attachment: lease.identity.id,
                generation: lease.generation,
                cleanup,
            },
        }
    }
    fn reply(
        lease: &Lease,
        id: RequestId,
        mut outcome: Result<Reply, Failure>,
        cleanup: Option<CleanupResult>,
    ) -> Output {
        // Only TextContext carries the verified physical geometry. A request
        // reply must not provide an unbound caret to a future native IME client.
        if let Ok(reply) = &mut outcome {
            reply.context.caret = None;
        }
        Output {
            connection: lease.identity.connection_id,
            event: ServerEvent::TextResult {
                request_id: id,
                attachment: lease.identity.id,
                generation: Some(lease.generation),
                outcome,
                cleanup,
            },
        }
    }

    fn context(
        lease: &Lease,
        mut context: Context,
        geometry: Option<WindowSnapshot>,
        output: &mut Vec<Output>,
    ) {
        if lease.lifecycle.closing {
            return;
        }
        let Ok(current) = lease.target.snapshot() else {
            return;
        };
        if !current.foreground || !current.enabled || !current.visible || current.minimized {
            return;
        }
        if !geometry
            .as_ref()
            .is_some_and(|previous| geometry_matches(previous, &current))
        {
            context.caret = None;
            context.clipped = true;
        }
        output.push(Output {
            connection: lease.identity.connection_id,
            event: ServerEvent::TextContext {
                attachment: lease.identity.id,
                generation: lease.generation,
                window_id: lease.target.id().value(),
                geometry: anyremote_session::TextGeometry {
                    position_revision: current.position_revision,
                    layout_revision: current.layout_revision,
                    input_revision: current.input_revision,
                    window: [
                        current.window.left,
                        current.window.top,
                        current.window.right,
                        current.window.bottom,
                    ],
                    client: [
                        current.client.left,
                        current.client.top,
                        current.client.right,
                        current.client.bottom,
                    ],
                    dpi: current.dpi,
                },
                context,
            },
        });
    }
}

fn observed_revisions(snapshot: &WindowSnapshot) -> (u64, u64, u64) {
    (
        snapshot.input_revision,
        snapshot.position_revision,
        snapshot.layout_revision,
    )
}

fn geometry_matches(before: &WindowSnapshot, after: &WindowSnapshot) -> bool {
    // Keep `input_revision` in `observed_revisions` so focus/caret WinEvents
    // trigger refreshes, but do not invalidate an already observed caret when
    // only non-geometric `input_revision` advanced while window bounds/DPI
    // stayed identical.
    before.id == after.id
        && before.position_revision == after.position_revision
        && before.layout_revision == after.layout_revision
        && before.window == after.window
        && before.client == after.client
        && before.dpi == after.dpi
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;
