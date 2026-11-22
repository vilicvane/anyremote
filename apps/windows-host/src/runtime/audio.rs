//! Actor-side APP audio authority. PCM never creates or renews a window grant.
use super::*;
use crate::audio::{Notice, Scope};

impl Runtime {
    fn audio_target(&mut self, connection: u64, attachment: u64) -> Result<TrackedWindow> {
        // A new route requires a coherent catalog. An established process
        // capture does not depend on desktop geometry or unrelated WinEvents.
        self.require_observed()?;
        self.retained_audio_root(connection, attachment)
    }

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
                if !self.app_audio {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: Some(attachment),
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "APP process audio was not locally authorized",
                            ),
                        },
                    );
                    return Ok(true);
                }
                let target = self.audio_target(connection, attachment)?;
                self.audio
                    .start(connection, request.id, attachment, target, profile)?;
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

    pub(super) fn cancel_audio_attachment(&self, connection: u64, attachment: u64) {
        self.audio
            .cancel_matching(Some(connection), Some(attachment));
    }
    pub(super) fn cancel_audio_connection(&self, connection: u64) {
        self.audio.cancel_matching(Some(connection), None);
    }
    pub(super) fn cancel_audio_all(&self) {
        self.audio.cancel_matching(None, None);
    }

    pub(super) fn advance_audio(&mut self) {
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
            self.control_event(
                scope.connection,
                ServerEvent::Error {
                    request_id: request,
                    attachment: Some(scope.attachment),
                    error: reason.clone().unwrap_or_else(|| {
                        Self::failure(
                            ErrorCode::Unavailable,
                            "APP audio ended before capture was admitted",
                        )
                    }),
                },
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
