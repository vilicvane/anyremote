//! Admission and cleanup for the locally granted Windows logon lifetime.
use super::*;
use anyremote_session::WindowsSessionReason;

impl Runtime {
    pub(super) fn record_user_activity(&mut self) {
        if let Err(error) = self.authority.record_user_activity() {
            // Input has already been applied or admitted asynchronously. Keep
            // its result truthful, but retire authority if its idle accounting
            // channel is broken instead of silently operating with stale data.
            crate::diagnostic!("Windows input activity notification failed: {error:#}");
            let was_allowed = self.authority.allowed();
            let revoked = self.authority.revoke(WindowsSessionReason::Unavailable);
            if was_allowed && !self.authority.allowed() {
                self.retire_session();
            }
            if let Err(error) = revoked {
                crate::diagnostic!("Windows session retirement notification failed: {error:#}");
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
                        attachment: control_error_attachment(&request.command),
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
            self.sync_shutdown_reason();
            self.broadcast(ServerEvent::WindowsSessionChanged {
                status: self.authority.info(),
            });
        }
        self.sync_clipboard_sync_authority();
        observed.map(|_| ())
    }

    fn sync_shutdown_reason(&self) {
        let reason: &'static [u8] = match self.authority.info().reason {
            Some(WindowsSessionReason::LocalTakeover) => b"local session active",
            Some(WindowsSessionReason::ExplicitReturn) => b"control returned to host",
            _ => b"session closed",
        };
        *self
            .shutdown_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reason;
    }

    fn retire_session(&mut self) {
        self.sync_shutdown_reason();
        self.cancel_microphone_all();
        self.cancel_audio_all();
        self.clipboard_exchange.cancel();
        self.sync_clipboard_sync_authority();
        self.assets.cancel(None, None);
        self.clear_asset_changes();
        self.clear_attention();
        let revoked = Self::failure(
            ErrorCode::SessionUnavailable,
            "Windows session authority was revoked",
        );
        self.cancel_all_window_attaches(revoked.clone());
        self.retire_parallel(None, RetirementReason::Failure(revoked.clone()));
        // Retire before dispatching another network request. A queued reset or
        // activation can never restore this generation's local authority.
        self.activation = None;
        if let Some(high_input::Work::Bind { cancelled, .. }) = &mut self.broker_work {
            *cancelled = true;
        }
        if let Some(broker) = &self.input_broker {
            broker.borrow_mut().shutdown();
        }
        self.retire_unsolicited(RetirementReason::Failure(revoked));
        if let Some(owner) = self.text.owner().cloned() {
            self.text.revoke(owner.id);
        }
        self.sync_text_profile_lease();
        self.broadcast(ServerEvent::WindowsSessionChanged {
            status: self.authority.info(),
        });
    }

    /// Every runtime exit retires the grant before reporting terminal cleanup,
    /// including startup/listener errors that did not receive a local Return.
    pub(super) fn retire_for_shutdown(&mut self) -> Result<()> {
        self.cancel_microphone_all();
        self.cancel_audio_all();
        let was_allowed = self.authority.allowed();
        let revoked = self.authority.revoke(WindowsSessionReason::Unavailable);
        if was_allowed && !self.authority.allowed() {
            self.retire_session();
        }
        self.sync_shutdown_reason();
        revoked.map(|_| ())
    }

    pub(super) fn confirm_session_cleanup(&mut self) -> Result<()> {
        if self.authority.allowed() {
            return Ok(());
        }
        let cleanup = self.poll_terminal_cleanup(false);
        self.confirm_session_cleanup_with(cleanup)
    }

    pub(super) fn confirm_session_cleanup_with(&mut self, cleanup: CleanupResult) -> Result<()> {
        if self.authority.allowed() {
            return Ok(());
        }
        if self.authority.cleanup(cleanup)? {
            self.broadcast(ServerEvent::WindowsSessionChanged {
                status: self.authority.info(),
            });
        }
        Ok(())
    }
}
