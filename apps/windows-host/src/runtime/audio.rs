//! Actor-side APP audio authority. PCM never creates or renews a window grant.
use super::*;
use crate::audio::{Notice, Scope};
use anyremote_session::audio::AudioProfile;

/// No WASAPI worker, generation, or packet grant exists until admission succeeds.
pub(super) struct PendingStart {
    request: RequestId,
    attachment: u64,
    target: TrackedWindow,
    profile: AudioProfile,
    was_selected: bool,
    desktop_revision: u64,
    authority_revision: u64,
    deadline: Instant,
}

impl Runtime {
    /// Revalidate the already admitted root without treating a temporarily
    /// incomplete desktop enumeration as revocation. The actor still reconciles
    /// its catalog normally; terminal observation faults and actual scope/lifetime
    /// changes fail closed. This does not create a new grant from cached geometry.
    pub(super) fn retained_audio_root(
        &self,
        connection: u64,
        attachment: u64,
    ) -> Result<TrackedWindow> {
        ensure!(
            self.authority.allowed(),
            "Windows session audio authority ended"
        );
        ensure!(
            self.ordinary_desktop_ready(),
            "ordinary desktop audio authority ended"
        );
        ensure!(
            self.clients.contains_key(&connection),
            "audio connection ended"
        );
        ensure!(
            self.catalog_fault.is_none(),
            "audio catalog observation failed"
        );
        let identity = self.state.attachment(connection, attachment)?;
        let ViewTarget::Window { app_id, window_id } = identity.target else {
            anyhow::bail!("APP audio requires an authorized APP window attachment");
        };
        let member = self
            .catalog
            .members
            .get(&window_id)
            .context("APP audio source left the catalog")?;
        ensure!(
            member.app_id == app_id
                && member.role == WindowRole::Independent
                && member.target.id().value() == window_id,
            "APP audio source grant changed"
        );
        member.target.validate()?;
        Ok(member.target.clone())
    }

    pub(super) fn audio_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        match request.command {
            Command::StartAppAudio {
                attachment,
                profile,
            } => {
                let denied = if !self.app_audio {
                    Some(Self::failure(
                        ErrorCode::Unavailable,
                        "APP process audio was not locally authorized",
                    ))
                } else if self.pending_audio_starts.contains_key(&connection) {
                    Some(Self::failure(
                        ErrorCode::Busy,
                        "an APP audio start is already pending",
                    ))
                } else if self.view_selection_from(connection, attachment) {
                    Some(Self::failure(
                        ErrorCode::StaleAttachment,
                        "audio selection is changing",
                    ))
                } else {
                    None
                };
                if let Some(error) = denied {
                    self.audio_start_error(connection, request.id, attachment, error);
                    return Ok(true);
                }
                let target = self.retained_audio_root(connection, attachment)?;
                if self.audio_catalog_ready() {
                    self.audio
                        .start(connection, request.id, attachment, target, profile)?;
                    return Ok(true);
                }
                self.audio.check_start(connection)?;
                self.pending_audio_starts.insert(
                    connection,
                    PendingStart {
                        request: request.id,
                        attachment,
                        target,
                        profile,
                        was_selected: self.state.snapshot().selected_attachment == Some(attachment),
                        desktop_revision: self.input_desktop.current().revision,
                        authority_revision: self.authority.info().revision,
                        // A continuously changing catalog must also finish the original
                        // request. The ordinary actor observes it on native events.
                        deadline: Instant::now() + Duration::from_secs(2),
                    },
                );
            }
            Command::StopAppAudio {
                attachment,
                generation,
            } => {
                // Stop remains legal after session/catalog retirement. The exact
                // retained stream, connection and generation still have to match.
                self.audio
                    .stop(connection, request.id, attachment, generation)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn audio_start_deadline(&self) -> Option<Instant> {
        self.pending_audio_starts
            .values()
            .map(|start| start.deadline)
            .min()
    }

    fn audio_catalog_ready(&self) -> bool {
        self.observation_recovery.is_none() && self.observed == self.tracker.revision()
    }

    #[cfg(test)]
    pub(super) fn expire_audio_start_for_test(&mut self, connection: u64) {
        self.pending_audio_starts
            .get_mut(&connection)
            .expect("pending audio start")
            .deadline = Instant::now();
    }

    pub(super) fn cancel_leaving_audio_start(&mut self, connection: u64, new_selection: u64) {
        if self
            .pending_audio_starts
            .get(&connection)
            .is_some_and(|start| start.was_selected && start.attachment != new_selection)
        {
            self.reject_audio_start(
                connection,
                Self::failure(
                    ErrorCode::StaleAttachment,
                    "audio selection changed before capture started",
                ),
            );
        }
    }

    fn reject_audio_start(&mut self, connection: u64, error: Failure) {
        if let Some(start) = self.pending_audio_starts.remove(&connection) {
            self.audio_start_error(connection, start.request, start.attachment, error);
        }
    }

    fn audio_start_error(
        &mut self,
        connection: u64,
        request_id: RequestId,
        attachment: u64,
        error: Failure,
    ) {
        self.control_event(
            connection,
            ServerEvent::Error {
                request_id,
                attachment: Some(attachment),
                error,
            },
        );
    }

    fn audio_start_ready(
        &self,
        connection: u64,
        start: &PendingStart,
    ) -> std::result::Result<bool, Failure> {
        if !self.app_audio
            || !self.ordinary_desktop_ready()
            || self.input_desktop.current().revision != start.desktop_revision
            || self.authority.info().revision != start.authority_revision
        {
            return Err(Self::failure(
                ErrorCode::SessionUnavailable,
                "audio authority changed before capture started",
            ));
        }
        if let Some(failure) = &self.catalog_fault {
            return Err(failure.clone());
        }
        let current = self
            .retained_audio_root(connection, start.attachment)
            .map_err(|error| Self::failure(control_error_code(&error), error))?;
        if current.id() != start.target.id()
            || (start.was_selected
                && (self.state.snapshot().selected_attachment != Some(start.attachment)
                    || self.view_selection_from(connection, start.attachment)))
        {
            return Err(Self::failure(
                ErrorCode::StaleAttachment,
                "audio target changed before capture started",
            ));
        }
        if Instant::now() >= start.deadline {
            return Err(Self::failure(
                ErrorCode::StaleGeometry,
                "window catalog did not settle before the audio start deadline",
            ));
        }
        Ok(self.audio_catalog_ready())
    }

    fn advance_audio_start(&mut self, connection: u64) {
        let Some(pending) = self.pending_audio_starts.get(&connection) else {
            return;
        };
        match self.audio_start_ready(connection, pending) {
            Ok(false) => return,
            Err(error) => {
                self.reject_audio_start(connection, error);
                return;
            }
            Ok(true) => {}
        }
        let start = self
            .pending_audio_starts
            .remove(&connection)
            .expect("checked pending start");
        if let Err(error) = self.audio.start(
            connection,
            start.request,
            start.attachment,
            start.target,
            start.profile,
        ) {
            self.audio_start_error(
                connection,
                start.request,
                start.attachment,
                Self::failure(control_error_code(&error), error),
            );
        }
    }

    pub(super) fn cancel_audio_attachment(&mut self, connection: u64, attachment: u64) {
        if self
            .pending_audio_starts
            .get(&connection)
            .is_some_and(|start| start.attachment == attachment)
        {
            self.reject_audio_start(
                connection,
                Self::failure(
                    ErrorCode::StaleAttachment,
                    "audio view retired before capture started",
                ),
            );
        }
        self.audio
            .cancel_matching(Some(connection), Some(attachment));
    }
    pub(super) fn cancel_audio_connection(&mut self, connection: u64) {
        self.pending_audio_starts.remove(&connection);
        self.audio.cancel_matching(Some(connection), None);
    }
    pub(super) fn cancel_audio_all(&mut self) {
        for connection in self
            .pending_audio_starts
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.reject_audio_start(
                connection,
                Self::failure(
                    ErrorCode::SessionUnavailable,
                    "audio authority ended before capture started",
                ),
            );
        }
        self.audio.cancel_matching(None, None);
    }

    pub(super) fn advance_audio(&mut self) {
        for connection in self
            .pending_audio_starts
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.advance_audio_start(connection);
        }
        for (scope, original) in self.audio.scopes() {
            if !self.app_audio
                || !self
                    .retained_audio_root(scope.connection, scope.attachment)
                    .is_ok_and(|current| current.id() == original.id())
                || original.validate().is_err()
            {
                self.cancel_audio_attachment(scope.connection, scope.attachment);
            }
        }
        for notice in self.audio.drain() {
            match notice {
                Notice::Started { scope, request } => self.control_event(
                    scope.connection,
                    ServerEvent::AppAudioStarted {
                        request_id: request,
                        attachment: scope.attachment,
                        generation: scope.generation,
                        profile: scope.profile,
                    },
                ),
                Notice::Frame { scope, delivery } => {
                    if Instant::now() < delivery.expires
                        && *delivery.allowed.borrow()
                        && let Some(client) = self.clients.get(&scope.connection)
                    {
                        // Bounded loss is indicated by generation/sequence gaps.
                        // Never block the actor or retain an expired PCM backlog.
                        let _ = client.audio.try_send(delivery);
                    }
                }
                Notice::Stopped {
                    scope,
                    start_request,
                    stop_request,
                    result,
                } => {
                    self.audio_stopped(scope, start_request, stop_request, result);
                }
            }
        }
    }

    fn audio_stopped(
        &mut self,
        scope: Scope,
        start_request: Option<RequestId>,
        stop_request: Option<RequestId>,
        result: Result<()>,
    ) {
        let reason = result
            .err()
            .map(|error| Self::failure(ErrorCode::Platform, error));
        if let Some(request) = start_request {
            self.audio_start_error(
                scope.connection,
                request,
                scope.attachment,
                reason.clone().unwrap_or_else(|| {
                    Self::failure(
                        ErrorCode::Unavailable,
                        "APP audio ended before capture was admitted",
                    )
                }),
            );
        }
        if start_request.is_none() || stop_request.is_some() {
            self.control_event(
                scope.connection,
                ServerEvent::AppAudioStopped {
                    request_id: stop_request,
                    attachment: scope.attachment,
                    generation: scope.generation,
                    reason,
                },
            );
        }
    }

    pub(super) fn audio_cleanup(&mut self) -> CleanupResult {
        self.advance_audio();
        if self.audio.is_empty() {
            CleanupResult::Complete
        } else {
            CleanupResult::Pending {
                error: Self::failure(
                    ErrorCode::CleanupPending,
                    "APP audio native capture threads have not exited",
                ),
            }
        }
    }
}
