//! Admission and cleanup for the locally granted Windows logon lifetime.
use super::*;
use anyremote_session::WindowsSessionReason;

impl Runtime {
    pub(super) fn record_user_activity(&mut self) {
        if let Err(error) = self.authority.record_user_activity() {
            // Input has already been applied or admitted asynchronously. Keep
            // its result truthful, but retire authority if its idle accounting
            // channel is broken instead of silently operating with stale data.
            eprintln!("Windows input activity notification failed: {error:#}");
            let was_allowed = self.authority.allowed();
            let revoked = self.authority.revoke(WindowsSessionReason::Unavailable);
            if was_allowed && !self.authority.allowed() {
                self.retire_session();
            }
            if let Err(error) = revoked {
                eprintln!("Windows session retirement notification failed: {error:#}");
            }
        }
    }

    pub(super) fn session_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        match request.command {
            Command::WindowsSessionStatus => {
                self.control_event(
                    connection,
                    ServerEvent::WindowsSessionStatus {
                        request_id: request.id,
                        status: self.authority.info(),
                    },
                );
                return Ok(true);
            }
            Command::ReturnLocal { expected_revision } => {
                if expected_revision != self.authority.info().revision {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::StaleSession,
                                "Windows session revision changed; query before returning",
                            ),
                        },
                    );
                    return Ok(true);
                }
                let was_allowed = self.authority.allowed();
                let revoked = self.authority.revoke(WindowsSessionReason::ExplicitReturn);
                if was_allowed && !self.authority.allowed() {
                    self.retire_session();
                }
                revoked?;
                self.confirm_session_cleanup()?;
                self.control_event(
                    connection,
                    ServerEvent::LocalReturnRequested {
                        request_id: request.id,
                        status: self.authority.info(),
                    },
                );
                return Ok(true);
            }
            Command::ListLaunchers
            | Command::ListApps
            | Command::ListWindows
            | Command::ListDisplays
            | Command::Status
            | Command::Detach { .. } => {}
            _ if !self.authority.allowed() => {
                self.control_event(
                    connection,
                    ServerEvent::Error {
                        request_id: request.id,
                        attachment: None,
                        error: Self::failure(
                            ErrorCode::SessionUnavailable,
                            "Windows session authority was revoked; a new local grant is required",
                        ),
                    },
                );
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    pub(super) fn observe_authority(&mut self) -> Result<()> {
        let was_allowed = self.authority.allowed();
        let revision = self.authority.info().revision;
        let observed = self.authority.poll();
        if was_allowed && !self.authority.allowed() {
            self.retire_session();
        } else if revision != self.authority.info().revision {
            self.broadcast(ServerEvent::WindowsSessionChanged {
                status: self.authority.info(),
            });
        }
        observed.map(|_| ())
    }

    fn retire_session(&mut self) {
        // Retire before dispatching another network request. A queued reset or
        // activation can never restore this generation's local authority.
        self.activation = None;
        self.retire_unsolicited(RetirementReason::Failure(Self::failure(
            ErrorCode::SessionUnavailable,
            "Windows session authority was revoked",
        )));
        if let Some(owner) = self.text.owner().cloned() {
            self.text.revoke(owner.id);
        }
        self.broadcast(ServerEvent::WindowsSessionChanged {
            status: self.authority.info(),
        });
    }

    pub(super) fn confirm_session_cleanup(&mut self) -> Result<()> {
        if self.authority.allowed() {
            return Ok(());
        }
        let cleanup = match InputController::recover_pending() {
            Err(error) => CleanupResult::Pending {
                error: Self::failure(ErrorCode::CleanupPending, error),
            },
            Ok(()) => {
                let text = self
                    .text
                    .owner()
                    .map_or(CleanupResult::Complete, |owner| self.text.cleanup(owner.id));
                if matches!(text, CleanupResult::Complete)
                    && let LeaseState::Releasing { attachment } = self.state.snapshot().lease
                {
                    self.state.confirm_released(attachment)?;
                    self.lease_changed();
                }
                text
            }
        };
        if self.authority.cleanup(cleanup)? {
            self.broadcast(ServerEvent::WindowsSessionChanged {
                status: self.authority.info(),
            });
        }
        Ok(())
    }
}
