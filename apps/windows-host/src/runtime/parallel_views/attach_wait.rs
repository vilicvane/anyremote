//! Retain an explicit APP open only while its read-only admission is unsettled.
use super::attach_preparation::{AttachRead, AttachTarget};
use super::*;
use std::collections::VecDeque;

const TEXT_CLEANUP_ATTACH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(in crate::runtime) struct AttachWait {
    queue: VecDeque<Pending>,
}

struct Pending {
    connection: u64,
    request: RequestId,
    target: AttachTarget,
    authority_revision: u64,
    desktop_revision: u64,
    original_views: Vec<u64>,
    deadline: Instant,
    after_observation: Option<u64>,
    wait_stage: Option<&'static str>,
}

impl AttachWait {
    #[cfg(test)]
    pub(in crate::runtime) fn len(&self) -> usize {
        self.queue.len()
    }

    pub(in crate::runtime) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl Pending {
    fn waiting(&mut self, stage: &'static str) {
        if self.wait_stage.is_none() {
            self.wait_stage = Some(stage);
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "window_attach_wait", "connection_id": self.connection,
                    "request_id": self.request, "window_id": self.target.target.id().value(),
                    "stage": stage,
                })
            );
        }
    }

    fn finished(&self, outcome: &str, error: Option<ErrorCode>) {
        if let Some(stage) = self.wait_stage {
            crate::diagnostic!(
                "{}",
                serde_json::json!({
                    "event": "window_attach_finished", "connection_id": self.connection,
                    "request_id": self.request, "window_id": self.target.target.id().value(),
                    "stage": stage, "outcome": outcome, "error": error,
                })
            );
        }
    }
}

impl Runtime {
    pub(in crate::runtime) fn request_window_attach(
        &mut self,
        connection: u64,
        request: RequestId,
        window_id: u64,
    ) -> Result<()> {
        self.request_window_attach_with_observation(
            connection,
            request,
            window_id,
            Self::require_observed,
        )
    }

    pub(in crate::runtime) fn request_window_attach_with_observation(
        &mut self,
        connection: u64,
        request: RequestId,
        window_id: u64,
        observe: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        // A repeated pending request cannot replace its original target or earn
        // a second terminal reply. A different request for that root is Busy.
        if self
            .pending_attaches
            .queue
            .iter()
            .any(|p| p.connection == connection && p.request == request)
        {
            return Ok(());
        }
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        ensure!(
            self.ordinary_desktop_ready(),
            "ordinary desktop authority ended"
        );
        if !self.pending_attaches.queue.is_empty()
            && let Some(error) = &self.catalog_fault
        {
            self.attach_wait_error(connection, request, error.clone());
            return Ok(());
        }
        if self.view_count() + self.pending_attaches.queue.len() >= media_routes::MAX_VIEWS
            || self
                .pending_attaches
                .queue
                .iter()
                .any(|p| p.target.target.id().value() == window_id)
        {
            self.attach_wait_error(
                connection,
                request,
                Self::failure(
                    ErrorCode::Busy,
                    "window open capacity or root is already reserved",
                ),
            );
            return Ok(());
        }
        // Native input quarantine is terminal; only an active, tracked async
        // text-session close, pending viewport work, and unsettled catalog
        // reads may defer admission before resource allocation.
        let text_cleanup_busy = self.check_window_attach_deferring_text_cleanup(window_id, true)?;
        // A returning tab can publish its replacement HWND while the other
        // mapping is still restoring its viewport. Keep the actual open
        // request through that transaction, before allocating any resources.
        let viewport_busy = self.viewport.busy();
        let mut budget = Duration::from_secs(1);
        if viewport_busy {
            budget += viewport::CHANGE_TIMEOUT;
        }
        if text_cleanup_busy {
            budget += TEXT_CLEANUP_ATTACH_TIMEOUT;
        }
        let mut pending = Pending {
            connection,
            request,
            target: self.capture_attach(window_id)?,
            authority_revision: self.authority.info().revision,
            desktop_revision: self.input_desktop.current().revision,
            original_views: self
                .active
                .iter()
                .map(|view| view.identity.id)
                .chain(self.parallel.parked.keys().copied())
                .collect(),
            deadline: Instant::now() + budget,
            after_observation: None,
            wait_stage: None,
        };
        if viewport_busy || text_cleanup_busy || !self.pending_attaches.queue.is_empty() {
            pending.waiting(if viewport_busy {
                "viewport"
            } else if text_cleanup_busy {
                "text_cleanup"
            } else {
                "prior_open"
            });
            self.pending_attaches.queue.push_back(pending);
            return Ok(());
        }
        // The normal path never enters the queue. Reconciliation can retire
        // resources, so admission rechecks this retained scope after observing.
        // During an active sibling drag/capture handoff, continuous cursor
        // motion advances the desktop WinEvent revision on every move; passive
        // attachment still validates the live target HWND in prepare_window_attach.
        let waiting = if self.passive_sibling_attach_ready() {
            self.attempt_window_attach(pending)
        } else {
            match observe(self) {
                Ok(()) => self.attempt_window_attach(pending),
                Err(error) => self.attach_read_error(pending, error, "catalog"),
            }
        };
        if let Some(pending) = waiting {
            self.pending_attaches.queue.push_front(pending);
        }
        Ok(())
    }

    pub(in crate::runtime) fn window_attach_deadline(&self) -> Option<Instant> {
        self.pending_attaches.queue.iter().map(|p| p.deadline).min()
    }

    #[cfg(test)]
    pub(in crate::runtime) fn expire_window_attaches_for_test(&mut self, connection: u64) {
        for pending in &mut self.pending_attaches.queue {
            if pending.connection == connection {
                pending.deadline = Instant::now();
            }
        }
    }

    pub(in crate::runtime) fn drop_window_attaches(&mut self, connection: u64) {
        self.pending_attaches.queue.retain(|p| {
            if p.connection == connection {
                p.finished("disconnected", None);
                false
            } else {
                true
            }
        });
    }

    pub(in crate::runtime) fn cancel_window_attaches(&mut self, connection: u64, error: Failure) {
        for _ in 0..self.pending_attaches.queue.len() {
            let p = self
                .pending_attaches
                .queue
                .pop_front()
                .expect("bounded queue");
            if p.connection == connection {
                self.reject_attach_wait(p, error.clone());
            } else {
                self.pending_attaches.queue.push_back(p);
            }
        }
    }

    pub(in crate::runtime) fn cancel_all_window_attaches(&mut self, error: Failure) {
        for p in std::mem::take(&mut self.pending_attaches.queue) {
            self.reject_attach_wait(p, error.clone());
        }
    }

    pub(in crate::runtime) fn advance_window_attaches(&mut self) {
        // No native snapshot on media wakes. Expiry, current cached scope and
        // actual grant revocation do not wait behind another root's observation.
        for _ in 0..self.pending_attaches.queue.len() {
            let p = self
                .pending_attaches
                .queue
                .pop_front()
                .expect("bounded queue");
            match self.attach_wait_scope(&p) {
                Ok(()) => self.pending_attaches.queue.push_back(p),
                Err(error) => self.reject_attach_wait(p, error),
            }
        }
        while let Some(p) = self.pending_attaches.queue.front() {
            if self.viewport.busy() {
                break;
            }
            if matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }) {
                let window_id = p.target.target.id().value();
                let poll_requested = p.wait_stage != Some("text_cleanup");
                match self.check_window_attach_deferring_text_cleanup(window_id, poll_requested) {
                    Ok(true) => {
                        if let Some(front) = self.pending_attaches.queue.front_mut() {
                            front.waiting("text_cleanup");
                        }
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        let p = self
                            .pending_attaches
                            .queue
                            .pop_front()
                            .expect("front exists");
                        self.reject_attach_wait(
                            p,
                            Self::failure(control_error_code(&error), error),
                        );
                        continue;
                    }
                }
            }
            let p = self.pending_attaches.queue.front().expect("front exists");
            let sibling_ready = self.passive_sibling_attach_ready();
            if !sibling_ready
                && (p.after_observation == Some(self.observation_generation)
                    || self.check_observed().is_err())
            {
                break;
            }
            let p = self
                .pending_attaches
                .queue
                .pop_front()
                .expect("front exists");
            match self
                .check_window_attach_deferring_text_cleanup(p.target.target.id().value(), true)
            {
                Ok(true) => {
                    let mut p = p;
                    p.waiting("text_cleanup");
                    self.pending_attaches.queue.push_front(p);
                    break;
                }
                Ok(false) => {}
                Err(error) => {
                    self.reject_attach_wait(p, Self::failure(control_error_code(&error), error));
                    continue;
                }
            }
            if let Some(waiting) = self.attempt_window_attach(p) {
                self.pending_attaches.queue.push_front(waiting);
                break;
            }
        }
    }

    fn attach_wait_scope(&self, p: &Pending) -> std::result::Result<(), Failure> {
        if Instant::now() >= p.deadline {
            let (code, message) = if p.wait_stage == Some("text_cleanup")
                && matches!(self.state.snapshot().lease, LeaseState::Releasing { .. })
            {
                (
                    ErrorCode::TextCleanupInProgress,
                    "previous text session cleanup did not finish in time",
                )
            } else {
                (
                    ErrorCode::StaleGeometry,
                    "window open observation timed out",
                )
            };
            return Err(Self::failure(code, message));
        }
        if !self.clients.contains_key(&p.connection) {
            return Err(Self::failure(
                ErrorCode::StaleSession,
                "window open connection ended",
            ));
        }
        if !self.ordinary_desktop_ready()
            || self.authority.info().revision != p.authority_revision
            || self.input_desktop.current().revision != p.desktop_revision
        {
            return Err(Self::failure(
                ErrorCode::SessionUnavailable,
                "window open authority changed",
            ));
        }
        if let Some(error) = &self.catalog_fault {
            return Err(error.clone());
        }
        if !p.original_views.is_empty()
            && !self
                .active
                .iter()
                .map(|view| view.identity.id)
                .chain(self.parallel.parked.keys().copied())
                .any(|id| p.original_views.contains(&id))
        {
            return Err(Self::failure(
                ErrorCode::StaleAttachment,
                "original views ended during window open",
            ));
        }
        if self
            .active
            .as_ref()
            .is_some_and(|view| !matches!(view.view, ViewResources::Window(_)))
            || self
                .active
                .iter()
                .map(|view| &view.identity)
                .chain(self.parallel.parked.values().map(|view| &view.identity))
                .any(|view| view.target.window_id() == Some(p.target.target.id().value()))
        {
            return Err(Self::failure(
                ErrorCode::Busy,
                "window open conflicts with a live view",
            ));
        }
        self.validate_attach_target(&p.target)
            .map_err(|error| Self::failure(control_error_code(&error), error))
    }

    // Some means a proven read-only conflict; None means the request completed.
    fn attempt_window_attach(&mut self, p: Pending) -> Option<Pending> {
        // This runs after check_window_attach, using the post-cleanup state.
        if let Err(error) = self.attach_wait_scope(&p) {
            self.reject_attach_wait(p, error);
            return None;
        }
        let prepared = match self.prepare_window_attach(&p.target) {
            Ok(AttachRead::Ready(prepared)) => prepared,
            Ok(AttachRead::ObservationChanged) => {
                return self.attach_read_error(
                    p,
                    anyremote_windows_control::Error::StateChanged.into(),
                    "root_read",
                );
            }
            Err(error) => {
                self.reject_attach_wait(p, Self::failure(control_error_code(&error), error));
                return None;
            }
        };
        if !self.passive_sibling_attach_ready()
            && let Err(error) = self.check_observed()
        {
            return self.attach_read_error(p, error, "final_catalog");
        }
        // A provider read may outlive the original wait budget. Do not begin
        // resource creation after that deadline, even with a valid snapshot.
        if p.wait_stage.is_some() && Instant::now() >= p.deadline {
            self.reject_attach_wait(
                p,
                Self::failure(
                    ErrorCode::StaleGeometry,
                    "window open observation timed out",
                ),
            );
            return None;
        }
        // The intent is outside the queue before the first resource-creating
        // operation. A StateChanged from commit is terminal, never replayed.
        match self.commit_window_attach(p.connection, p.request, *prepared) {
            Ok(()) => p.finished("attached", None),
            Err(error) => {
                self.reject_attach_wait(p, Self::failure(control_error_code(&error), error))
            }
        }
        None
    }

    fn passive_sibling_attach_ready(&self) -> bool {
        (self.active.is_some() || self.retained_drag.is_some())
            && self.catalog_fault.is_none()
            && self.thread_drag_active()
    }

    fn attach_read_error(
        &mut self,
        mut p: Pending,
        error: anyhow::Error,
        stage: &'static str,
    ) -> Option<Pending> {
        if let Err(scope_error) = self.attach_wait_scope(&p) {
            self.reject_attach_wait(p, scope_error);
        } else if matches!(
            error.downcast_ref(),
            Some(anyremote_windows_control::Error::StateChanged)
        ) {
            p.after_observation = Some(self.observation_generation);
            p.waiting(stage);
            return Some(p);
        } else {
            self.reject_attach_wait(p, Self::failure(control_error_code(&error), error));
        }
        None
    }

    fn reject_attach_wait(&mut self, p: Pending, error: Failure) {
        p.finished("error", Some(error.code));
        self.attach_wait_error(p.connection, p.request, error);
    }

    fn attach_wait_error(&mut self, connection: u64, request: RequestId, error: Failure) {
        self.control_event(
            connection,
            ServerEvent::Error {
                request_id: request,
                attachment: None,
                error,
            },
        );
    }
}
