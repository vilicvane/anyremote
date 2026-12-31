//! An explicit SelectView may outlive the old view's asynchronous text close.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Pending {
    connection: u64,
    request: RequestId,
    source: u64,
    target: u64,
    generation: u64,
    desktop_revision: u64,
    authority_revision: u64,
    started_at: Instant,
    deadline: Instant,
    after_generation: Option<u64>,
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
        let now = Instant::now();
        crate::diagnostic!(
            "view_selection_deferred source={} target={} text_gen={} stage={}",
            source,
            target,
            generation,
            self.text.stage_name(source).unwrap_or("none")
        );
        self.parallel.pending_selection = Some(Pending {
            connection,
            request,
            source,
            target,
            generation,
            desktop_revision: self.input_desktop.current().revision,
            authority_revision: self.authority.info().revision,
            started_at: now,
            // Bound the reply even if the adapter loses its terminal event.
            // Expiry leaves the original keyboard and text cleanup in force.
            deadline: now + Duration::from_secs(5),
            after_generation: None,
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
        self.advance_view_selection_with(Self::require_observed);
    }

    pub(in crate::runtime) fn advance_view_selection_with(
        &mut self,
        observe: impl FnOnce(&mut Self) -> Result<()>,
    ) {
        let Some(p) = self.parallel.pending_selection else {
            return;
        };
        match self.selection_ready(p, observe) {
            Ok(false) => {}
            Err(error) => self.reject_view_selection(error),
            Ok(true) => {
                // Directory reconciliation may itself have retired either view
                // and settled the request. Only the retained request may commit.
                if self.parallel.pending_selection == Some(p) {
                    self.parallel.pending_selection = None;
                    let waited_ms = p.started_at.elapsed().as_millis();
                    if waited_ms >= 50 {
                        crate::diagnostic!(
                            "view_selection_resumed source={} target={} waited_ms={}",
                            p.source,
                            p.target,
                            waited_ms
                        );
                    }
                    if let Err(error) =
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
    }

    fn selection_scope(&self, p: Pending) -> std::result::Result<(), Failure> {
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
        if let Some(failure) = &self.catalog_fault {
            return Err(failure.clone());
        }
        Ok(())
    }

    fn selection_targets(&self, p: Pending) -> std::result::Result<(), Failure> {
        let source = self
            .active
            .as_ref()
            .ok_or_else(|| Self::failure(ErrorCode::StaleAttachment, "selected view retired"))?;
        let source_window = source
            .view
            .window()
            .map_err(|error| Self::failure(ErrorCode::StaleAttachment, error))?;
        let target = self
            .parallel
            .parked
            .get(&p.target)
            .ok_or_else(|| Self::failure(ErrorCode::StaleAttachment, "target view retired"))?;
        for (identity, window) in [
            (&source.identity, &source_window.target),
            (&target.identity, &target.target),
        ] {
            if identity.target.window_id() != Some(window.id().value())
                || !self
                    .catalog
                    .members
                    .get(&window.id().value())
                    .is_some_and(|member| {
                        member.target.id() == window.id()
                            && member.role == WindowRole::Independent
                            && Some(member.app_id) == identity.target.app_id()
                    })
            {
                return Err(Self::failure(
                    ErrorCode::StaleAttachment,
                    "selection root left its application",
                ));
            }
            window
                .validate()
                .map_err(|error| Self::failure(ErrorCode::SourceClosed, error))?;
        }
        Ok(())
    }

    fn selection_ready(
        &mut self,
        p: Pending,
        observe: impl FnOnce(&mut Self) -> Result<()>,
    ) -> std::result::Result<bool, Failure> {
        self.selection_scope(p)?;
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
                if let Some(after) = p.after_generation {
                    self.selection_targets(p)?;
                    // The actor observes before advancing selection. Raw hints
                    // and unrelated media wakes cannot retry this admission;
                    // require a newer, successfully committed complete catalog.
                    if self.observation_generation == after || self.check_observed().is_err() {
                        return Ok(false);
                    }
                }
                if let Err(error) = observe(self) {
                    // observe() can release input or retire either attachment.
                    // A native hint may interrupt discovery or overtake its commit.
                    // Wait for the next completed catalog, even if recovery seals
                    // the same tracker revision. The original deadline still applies.
                    if matches!(
                        error.downcast_ref(),
                        Some(anyremote_windows_control::Error::StateChanged)
                    ) && self.parallel.pending_selection == Some(p)
                        && self.catalog_fault.is_none()
                        && (self.observation_recovery.is_some()
                            || self.observed < self.tracker.revision())
                        && self.observed_desktop_revision == self.desktop_catalog_revision()
                    {
                        self.selection_scope(p)?;
                        self.selection_targets(p)?;
                        if self.state.snapshot().lease == LeaseState::Available
                            && self.text.cleanup(p.source) == CleanupResult::Complete
                            && self.text.owner().is_none()
                        {
                            self.parallel
                                .pending_selection
                                .as_mut()
                                .expect("same pending selection")
                                .after_generation = Some(self.observation_generation);
                            return Ok(false);
                        }
                    }
                    return Err(Self::failure(control_error_code(&error), error));
                }
                self.selection_scope(p)?;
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
