//! An explicit SelectView may outlive the old view's asynchronous text close.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Pending {
    connection: u64,
    request: RequestId,
    source: u64,
    target: u64,
    generation: u64,
    desktop_revision: u64,
    authority_revision: u64,
    deadline: Instant,
}

impl Runtime {
    pub(super) fn defer_view_selection(
        &mut self,
        connection: u64,
        request: RequestId,
        target: u64,
        cleanup: &CleanupResult,
    ) -> bool {
        let LeaseState::Releasing { attachment: source } = self.state.snapshot().lease else {
            return false;
        };
        if !matches!(cleanup, CleanupResult::Pending { error } if error.code == ErrorCode::TextCleanupInProgress)
            || !self.ordinary_desktop_ready()
            || self.require_selected(connection, source).is_err()
        {
            return false;
        }
        let Some(generation) = self.text.closing_generation(source) else {
            return false;
        };
        self.parallel.pending_selection = Some(Pending {
            connection,
            request,
            source,
            target,
            generation,
            desktop_revision: self.input_desktop.current().revision,
            authority_revision: self.authority.info().revision,
            // Bound the reply even if the adapter loses its terminal event.
            // Expiry leaves the original keyboard and text cleanup in force.
            deadline: Instant::now() + Duration::from_secs(5),
        });
        true
    }

    pub(in crate::runtime) fn view_selection_deadline(&self) -> Option<Instant> {
        self.parallel
            .pending_selection
            .map(|pending| pending.deadline)
    }

    #[cfg(test)]
    pub(in crate::runtime) fn expire_view_selection_for_test(&mut self) {
        self.parallel
            .pending_selection
            .as_mut()
            .expect("pending selection")
            .deadline = Instant::now();
    }

    pub(in crate::runtime) fn view_selection_from(&self, connection: u64, source: u64) -> bool {
        self.parallel
            .pending_selection
            .is_some_and(|p| p.connection == connection && p.source == source)
    }

    pub(super) fn supersede_view_selection(&mut self) {
        self.reject_view_selection(Self::failure(
            ErrorCode::Busy,
            "superseded by a newer selection",
        ));
    }

    pub(in crate::runtime) fn retire_view_selection(&mut self, connection: u64, attachment: u64) {
        if self.parallel.pending_selection.is_some_and(|p| {
            p.connection == connection && (attachment == p.source || attachment == p.target)
        }) {
            self.reject_view_selection(Self::failure(
                ErrorCode::StaleAttachment,
                "view retired during selection",
            ));
        }
    }

    pub(in crate::runtime) fn reject_view_selection(&mut self, error: Failure) {
        if let Some(p) = self.parallel.pending_selection.take() {
            self.control_event(
                p.connection,
                ServerEvent::Error {
                    request_id: p.request,
                    attachment: Some(p.target),
                    error,
                },
            );
        }
    }

    pub(in crate::runtime) fn advance_view_selection(&mut self) {
        let Some(p) = self.parallel.pending_selection else {
            return;
        };
        match self.selection_ready(p) {
            Ok(false) => {}
            Err(error) => self.reject_view_selection(error),
            Ok(true) => {
                // Directory reconciliation may itself have retired either view
                // and settled the request. Only the retained request may commit.
                if self.parallel.pending_selection.take().is_some()
                    && let Err(error) =
                        self.finish_view_selection(p.connection, p.request, p.target)
                {
                    self.control_event(
                        p.connection,
                        ServerEvent::Error {
                            request_id: p.request,
                            attachment: Some(p.target),
                            error: Self::failure(control_error_code(&error), error),
                        },
                    );
                }
            }
        }
    }

    fn selection_ready(&mut self, p: Pending) -> std::result::Result<bool, Failure> {
        if Instant::now() >= p.deadline {
            return Err(Self::failure(
                ErrorCode::CleanupPending,
                "view selection timed out waiting for input cleanup",
            ));
        }
        if !self.ordinary_desktop_ready()
            || self.input_desktop.current().revision != p.desktop_revision
            || self.authority.info().revision != p.authority_revision
        {
            return Err(Self::failure(
                ErrorCode::SessionUnavailable,
                "Windows session or input desktop changed during selection",
            ));
        }
        if self.require_selected(p.connection, p.source).is_err()
            || self.state.attachment(p.connection, p.target).is_err()
            || !self.parallel.parked.contains_key(&p.target)
        {
            return Err(Self::failure(
                ErrorCode::StaleAttachment,
                "selection attachments changed",
            ));
        }
        if self.activation.is_some()
            || self.viewport.busy()
            || self.text.owner().is_some_and(|owner| owner.id != p.source)
            || self
                .text
                .generation(p.source)
                .is_some_and(|generation| generation != p.generation)
        {
            return Err(Self::failure(
                ErrorCode::Busy,
                "another operation took ownership during selection",
            ));
        }
        // Read the adapter directly: its state can move from progress to failure
        // without changing the joint recovery scheduler's text-complete bit.
        let text = self.text.cleanup(p.source);
        if let CleanupResult::Pending { error } = &text
            && (error.code != ErrorCode::TextCleanupInProgress
                || self.text.closing_generation(p.source) != Some(p.generation))
        {
            return Err(Self::failure(ErrorCode::CleanupPending, &error.message));
        }
        match self.poll_cleanup(false) {
            CleanupResult::Pending { error }
                if error.code == ErrorCode::TextCleanupInProgress
                    && self.state.snapshot().lease
                        == (LeaseState::Releasing {
                            attachment: p.source,
                        }) =>
            {
                Ok(false)
            }
            CleanupResult::Pending { error } => Err(error),
            CleanupResult::Complete
                if self.state.snapshot().lease == LeaseState::Available
                    && text == CleanupResult::Complete
                    && self.text.owner().is_none() =>
            {
                self.require_observed()
                    .map_err(|error| Self::failure(control_error_code(&error), error))?;
                let view = self.parallel.parked.get(&p.target).ok_or_else(|| {
                    Self::failure(
                        ErrorCode::StaleAttachment,
                        "target view retired during selection",
                    )
                })?;
                let member = self.catalog.members.get(&view.target.id().value());
                if !member.is_some_and(|member| {
                    member.role == WindowRole::Independent
                        && Some(member.app_id) == view.identity.target.app_id()
                }) {
                    return Err(Self::failure(
                        ErrorCode::StaleAttachment,
                        "target left the authorized application",
                    ));
                }
                view.target
                    .validate()
                    .map_err(|error| Self::failure(ErrorCode::SourceClosed, error))?;
                Ok(true)
            }
            CleanupResult::Complete => Err(Self::failure(
                ErrorCode::Busy,
                "input lease changed during selection",
            )),
        }
    }
}
