//! Actor-side APP audio authority. PCM never creates or renews a window grant.
use super::*;
use crate::audio::{AudioTarget, Notice, Scope};
use anyremote_session::audio::AudioProfile;

/// High-bit synthetic attachment namespace for mapped tray-icon audio streams
/// so they never collide with normal window/desktop attachment IDs (`1..`).
pub(super) const TRAY_AUDIO_ATTACHMENT_BASE: u64 = 1u64 << 60;

/// No WASAPI worker, generation, or packet grant exists until admission succeeds.
pub(super) struct PendingStart {
    request: RequestId,
    attachment: u64,
    target: TrackedWindow,
    profile: AudioProfile,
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
                } else if self
                    .pending_audio_starts
                    .contains_key(&(connection, attachment))
                {
                    Some(Self::failure(
                        ErrorCode::Busy,
                        "an APP audio start is already pending for this attachment",
                    ))
                } else {
                    None
                };
                if let Some(error) = denied {
                    self.audio_start_error(connection, request.id, attachment, error);
                    return Ok(true);
                }
                if attachment == anyremote_session::audio::SESSION_AUDIO_ATTACHMENT {
                    if !self.desktop_authorized
                        || !self.authority.allowed()
                        || !self.ordinary_desktop_ready()
                    {
                        self.audio_start_error(
                            connection,
                            request.id,
                            attachment,
                            Self::failure(
                                ErrorCode::SessionUnavailable,
                                "session audio is not currently authorized",
                            ),
                        );
                        return Ok(true);
                    }
                    let direct_sender = self.clients.get(&connection).map(|c| c.audio.clone());
                    self.audio.start_session(
                        connection,
                        request.id,
                        attachment,
                        profile,
                        direct_sender,
                    )?;
                    return Ok(true);
                }
                if self
                    .state
                    .attachment(connection, attachment)
                    .is_ok_and(|id| matches!(id.target, ViewTarget::Desktop { .. }))
                {
                    ensure!(
                        self.desktop_authorized
                            && self.authority.allowed()
                            && self.ordinary_desktop_ready()
                            && self.display_fault.is_none(),
                        "desktop session audio is not currently authorized"
                    );
                    ensure!(
                        self.active.as_ref().is_some_and(|active| {
                            active.identity.connection_id == connection
                                && active.identity.id == attachment
                                && matches!(active.view, ViewResources::Desktop(_))
                        }),
                        "desktop audio requires the active desktop attachment"
                    );
                    let direct_sender = self.clients.get(&connection).map(|c| c.audio.clone());
                    self.audio.start_desktop(
                        connection,
                        request.id,
                        attachment,
                        profile,
                        direct_sender,
                    )?;
                    return Ok(true);
                }
                let target = self.retained_audio_root(connection, attachment)?;
                if self.audio_catalog_ready() {
                    let direct_sender = self.clients.get(&connection).map(|c| c.audio.clone());
                    self.audio.start(
                        connection,
                        request.id,
                        attachment,
                        target,
                        profile,
                        direct_sender,
                    )?;
                    return Ok(true);
                }
                self.audio.check_start(connection, attachment)?;
                self.pending_audio_starts.insert(
                    (connection, attachment),
                    PendingStart {
                        request: request.id,
                        attachment,
                        target,
                        profile,
                        desktop_revision: self.input_desktop.current().revision,
                        authority_revision: self.authority.info().revision,
                        // A continuously changing catalog (for example during an
                        // initial MS-RDPEDISP display mode switch and viewport
                        // resize) must still finish the original request.
                        deadline: Instant::now() + Duration::from_secs(5),
                    },
                );
            }
            Command::StartTrayAudio {
                ref icon_id,
                profile,
            } => {
                if !self.app_audio
                    || !self.desktop_authorized
                    || !self.authority.allowed()
                    || !self.ordinary_desktop_ready()
                {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "tray process audio is not currently authorized",
                            ),
                        },
                    );
                    return Ok(true);
                }
                let Some(pid) = self.tray.watched_icon_pid(connection, icon_id) else {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "tray icon is not watched or has no live owning process",
                            ),
                        },
                    );
                    return Ok(true);
                };
                let attachment = self.next_tray_audio_attachment;
                self.next_tray_audio_attachment = self
                    .next_tray_audio_attachment
                    .checked_add(1)
                    .context("tray audio attachment namespace exhausted")?;
                let direct_sender = self.clients.get(&connection).map(|c| c.audio.clone());
                if let Err(error) = self.audio.start_tray_process(
                    connection,
                    request.id,
                    attachment,
                    icon_id.clone(),
                    pid,
                    profile,
                    direct_sender,
                ) {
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
    pub(super) fn expire_audio_start_for_test(&mut self, connection: u64, attachment: u64) {
        self.pending_audio_starts
            .get_mut(&(connection, attachment))
            .expect("pending audio start")
            .deadline = Instant::now();
    }

    fn reject_audio_start(&mut self, connection: u64, attachment: u64, error: Failure) {
        if let Some(start) = self.pending_audio_starts.remove(&(connection, attachment)) {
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
        crate::diagnostic!(
            "APP audio start rejected: connection={connection} attachment={attachment} request={} code={:?} error={}",
            request_id.get(),
            error.code,
            error.message,
        );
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
        if current.id() != start.target.id() {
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

    fn advance_audio_start(&mut self, connection: u64, attachment: u64) {
        let Some(pending) = self.pending_audio_starts.get(&(connection, attachment)) else {
            return;
        };
        match self.audio_start_ready(connection, pending) {
            Ok(false) => return,
            Err(error) => {
                self.reject_audio_start(connection, attachment, error);
                return;
            }
            Ok(true) => {}
        }
        let start = self
            .pending_audio_starts
            .remove(&(connection, attachment))
            .expect("checked pending start");
        let direct_sender = self.clients.get(&connection).map(|c| c.audio.clone());
        if let Err(error) = self.audio.start(
            connection,
            start.request,
            start.attachment,
            start.target,
            start.profile,
            direct_sender,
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
            .contains_key(&(connection, attachment))
        {
            self.reject_audio_start(
                connection,
                attachment,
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
        self.pending_audio_starts
            .retain(|&(conn, _), _| conn != connection);
        self.audio.cancel_matching(Some(connection), None);
    }
    pub(super) fn cancel_audio_all(&mut self) {
        for (connection, attachment) in self
            .pending_audio_starts
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.reject_audio_start(
                connection,
                attachment,
                Self::failure(
                    ErrorCode::SessionUnavailable,
                    "audio authority ended before capture started",
                ),
            );
        }
        self.audio.cancel_matching(None, None);
    }

    pub(super) fn advance_audio(&mut self) {
        for (connection, attachment) in self
            .pending_audio_starts
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.advance_audio_start(connection, attachment);
        }
        for (scope, target) in self.audio.scopes() {
            let valid = match target {
                AudioTarget::Window(original) => {
                    self.app_audio
                        && self
                            .retained_audio_root(scope.connection, scope.attachment)
                            .is_ok_and(|current| current.id() == original.id())
                        && original.validate().is_ok()
                }
                AudioTarget::TrayProcess { icon_id, pid } => {
                    self.app_audio
                        && self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready()
                        && self.tray.watched_icon_pid(scope.connection, &icon_id) == Some(pid)
                }
                AudioTarget::Desktop => {
                    self.app_audio
                        && self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready()
                        && self.display_fault.is_none()
                        && self.active.as_ref().is_some_and(|active| {
                            active.identity.connection_id == scope.connection
                                && active.identity.id == scope.attachment
                                && matches!(active.view, ViewResources::Desktop(_))
                        })
                }
                AudioTarget::Session => {
                    self.app_audio
                        && self.desktop_authorized
                        && self.authority.allowed()
                        && self.ordinary_desktop_ready()
                        && self.clients.contains_key(&scope.connection)
                }
            };
            if !valid {
                self.cancel_audio_attachment(scope.connection, scope.attachment);
            }
        }
        for notice in self.audio.drain() {
            match notice {
                Notice::Started { scope, request } => {
                    self.control_event(
                        scope.connection,
                        ServerEvent::AppAudioStarted {
                            request_id: request,
                            attachment: scope.attachment,
                            generation: scope.generation,
                            profile: scope.profile,
                        },
                    );
                    self.audio.admit_direct(scope.generation);
                }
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
