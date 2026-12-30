//! A selected, foreground APP owns the sole explicitly configured microphone
//! route. View selection and local focus loss revoke it; neither auto-resumes.
use super::*;
use crate::microphone::Notice;

impl Runtime {
    fn microphone_family(
        &mut self,
        connection: u64,
        attachment: u64,
    ) -> Result<(TrackedWindow, Vec<TrackedWindow>)> {
        self.require_observed()?;
        self.retained_microphone_family(connection, attachment)
    }

    /// An established microphone route needs current selection and the original
    /// authorized lifetime, not a quiet whole-desktop revision. Native foreground
    /// and owner-chain checks remain in Microphone::refresh and every Route::push;
    /// cached WindowSnapshot::foreground must neither revoke nor grant this route.
    pub(super) fn retained_microphone_family(
        &self,
        connection: u64,
        attachment: u64,
    ) -> Result<(TrackedWindow, Vec<TrackedWindow>)> {
        self.require_selected(connection, attachment)?;
        let target = self.retained_audio_root(connection, attachment)?;
        let identity = self.state.attachment(connection, attachment)?;
        let ViewTarget::Window { window_id, .. } = identity.target else {
            anyhow::bail!("microphone requires a selected APP window");
        };
        let family = self.catalog.family(window_id)?;
        Ok((
            target,
            family.into_iter().map(|member| member.target).collect(),
        ))
    }

    pub(super) fn microphone_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        match request.command {
            Command::RequestMicrophone { attachment } => {
                let Some(endpoint) = self.microphone_endpoint.clone() else {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: Some(attachment),
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "no explicitly configured virtual microphone endpoint",
                            ),
                        },
                    );
                    return Ok(true);
                };
                let (target, family) = self.microphone_family(connection, attachment)?;
                self.microphone
                    .start(connection, request.id, attachment, target, family, endpoint)?;
            }
            Command::StopMicrophone {
                attachment,
                generation,
            } => {
                self.microphone
                    .stop(connection, request.id, attachment, generation)?;
                self.clear_microphone_routes(Some(connection), Some(attachment));
            }
            Command::StartSessionMicrophone { profile } => {
                if self.session_microphone.is_none() {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "session virtual microphone is not enabled on this host",
                            ),
                        },
                    );
                    return Ok(true);
                }
                if !self.authority.allowed() {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "remote session is not currently allowed",
                            ),
                        },
                    );
                    return Ok(true);
                }
                let (generation, route, displaced) = self
                    .session_microphone
                    .as_mut()
                    .expect("checked above")
                    .start(connection, profile)?;
                if let Some(old) = displaced {
                    self.clear_microphone_routes(Some(old.connection), Some(old.attachment));
                    self.control_event(
                        old.connection,
                        ServerEvent::SessionMicrophoneStopped {
                            request_id: None,
                            generation: old.generation,
                            reason: Some(Self::failure(
                                ErrorCode::Busy,
                                "another controller started session microphone",
                            )),
                        },
                    );
                }
                if let Some(client) = self.clients.get(&connection) {
                    client.microphone.send_replace(Some(route));
                    crate::diagnostic!(
                        "session microphone started: conn={connection} gen={generation} profile={profile:?}"
                    );
                    self.control_event(
                        connection,
                        ServerEvent::SessionMicrophoneStarted {
                            request_id: request.id,
                            generation,
                            profile,
                        },
                    );
                } else if let Some(session_mic) = self.session_microphone.as_mut() {
                    let _ = session_mic.stop(connection, generation);
                }
            }
            Command::StopSessionMicrophone { generation } => {
                if let Some(session_mic) = self.session_microphone.as_mut() {
                    session_mic.stop(connection, generation)?;
                }
                crate::diagnostic!(
                    "session microphone stopped: conn={connection} gen={generation}"
                );
                self.clear_microphone_routes(
                    Some(connection),
                    Some(anyremote_session::audio::SESSION_MICROPHONE_ATTACHMENT),
                );
                self.control_event(
                    connection,
                    ServerEvent::SessionMicrophoneStopped {
                        request_id: Some(request.id),
                        generation,
                        reason: None,
                    },
                );
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn clear_microphone_routes(&self, connection: Option<u64>, attachment: Option<u64>) {
        for (&id, client) in &self.clients {
            let clear =
                connection.is_none_or(|c| c == id)
                    && client.microphone.borrow().as_ref().is_some_and(|route| {
                        attachment.is_none_or(|a| a == route.scope.attachment)
                    });
            if clear {
                client.microphone.send_replace(None);
            }
        }
    }
    pub(super) fn cancel_microphone_attachment(&self, connection: u64, attachment: u64) {
        self.microphone
            .cancel_matching(Some(connection), Some(attachment));
        self.clear_microphone_routes(Some(connection), Some(attachment));
    }
    pub(super) fn cancel_microphone_connection(&mut self, connection: u64) {
        self.microphone.cancel_matching(Some(connection), None);
        if let Some(session_mic) = self.session_microphone.as_mut() {
            let _ = session_mic.cancel_connection(connection);
        }
        self.clear_microphone_routes(Some(connection), None);
    }
    pub(super) fn cancel_microphone_all(&mut self) {
        self.microphone.cancel_matching(None, None);
        if let Some(session_mic) = self.session_microphone.as_mut()
            && let Some(old) = session_mic.cancel_all()
        {
            self.control_event(
                old.connection,
                ServerEvent::SessionMicrophoneStopped {
                    request_id: None,
                    generation: old.generation,
                    reason: None,
                },
            );
        }
        self.clear_microphone_routes(None, None);
    }

    pub(super) fn advance_microphone(&mut self) {
        if let Some(active) = self
            .session_microphone
            .as_mut()
            .and_then(|m| m.poll_demand_changed())
        {
            crate::diagnostic!("session microphone demand changed: active={active}");
            let ids: Vec<u64> = self.clients.keys().copied().collect();
            for conn in ids {
                self.control_event(conn, ServerEvent::MicrophoneDemand { active });
            }
        }
        if let Some(scope) = self.microphone.scope() {
            match self.retained_microphone_family(scope.connection, scope.attachment) {
                Ok((_, family)) => self.microphone.refresh(family),
                Err(_) => self.cancel_microphone_attachment(scope.connection, scope.attachment),
            }
        }
        for notice in self.microphone.drain() {
            match notice {
                Notice::Started { request, route } => {
                    let scope = route.scope;
                    if let Some(client) = self.clients.get(&scope.connection) {
                        client.microphone.send_replace(Some(route));
                        self.control_event(
                            scope.connection,
                            ServerEvent::MicrophoneStarted {
                                request_id: request,
                                attachment: scope.attachment,
                                generation: scope.generation,
                            },
                        );
                    } else {
                        self.cancel_microphone_connection(scope.connection);
                    }
                }
                Notice::Stopped {
                    scope,
                    start_request,
                    stop_request,
                    result,
                } => {
                    self.clear_microphone_routes(Some(scope.connection), Some(scope.attachment));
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
                                        "microphone route ended before renderer admission",
                                    )
                                }),
                            },
                        );
                    }
                    if start_request.is_none() || stop_request.is_some() {
                        self.control_event(
                            scope.connection,
                            ServerEvent::MicrophoneStopped {
                                request_id: stop_request,
                                attachment: scope.attachment,
                                generation: scope.generation,
                                reason,
                            },
                        );
                    }
                }
            }
        }
    }

    pub(super) fn microphone_cleanup(&mut self) -> CleanupResult {
        self.advance_microphone();
        if self.microphone.is_empty() {
            CleanupResult::Complete
        } else {
            CleanupResult::Pending {
                error: Self::failure(
                    ErrorCode::CleanupPending,
                    "virtual microphone renderer thread has not exited",
                ),
            }
        }
    }
}
