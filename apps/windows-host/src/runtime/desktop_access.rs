//! Fence ordinary-desktop resources at every observed interruption, even if
//! both the previous and current reads name Default after a rapid switch.
use super::*;
use anyremote_session::InputDesktopState;

impl Runtime {
    pub(super) fn ordinary_desktop_ready(&self) -> bool {
        let current = self.input_desktop.current();
        self.authority.allowed()
            && current.state == InputDesktopState::DefaultActive
            && Some(current.revision) == self.desktop_ready_revision
    }
    pub(super) fn desktop_catalog_revision(&self) -> Option<u64> {
        (self.desktop_authorized && self.ordinary_desktop_ready())
            .then(|| self.input_desktop.current().revision)
    }
    pub(super) fn input_desktop_event(&self) -> ServerEvent {
        let snapshot = self.input_desktop.current();
        ServerEvent::InputDesktopChanged {
            revision: snapshot.revision,
            state: snapshot.state,
        }
    }

    pub(super) fn observe_input_desktop(&mut self, recheck: bool) -> Result<()> {
        let allowed = self.authority.allowed();
        let update = if recheck {
            self.input_desktop.recheck(allowed)?
        } else {
            self.input_desktop.poll(allowed)?
        };
        let Some(snapshot) = update else {
            return Ok(());
        };
        self.desktop_ready_revision = None;
        self.authority.invalidate_mode_permits();
        self.broadcast(ServerEvent::InputDesktopChanged {
            revision: snapshot.revision,
            state: snapshot.state,
        });
        self.assets.cancel(None, None);
        self.clipboard_exchange.cancel();
        self.cancel_audio_all();
        self.cancel_microphone_all();
        self.clear_asset_changes();
        self.clear_attention();
        let error = Self::failure(
            ErrorCode::SessionUnavailable,
            "Windows input desktop changed; a new view and input epoch are required",
        );
        if let Some(a) = self.activation.take() {
            self.control_event(
                a.connection,
                ServerEvent::Error {
                    request_id: a.request,
                    attachment: Some(a.attachment),
                    error: error.clone(),
                },
            );
        }
        self.cancel_broker_attach_for_desktop(&error);
        self.cancel_all_window_attaches(error.clone());
        self.retire_parallel(None, RetirementReason::Failure(error.clone()));
        self.retire_unsolicited(RetirementReason::Failure(error));
        if let Some(owner) = self.text.owner().cloned() {
            self.text.revoke(owner.id);
        }
        if snapshot.state == InputDesktopState::DefaultActive {
            self.refresh_asset_changes();
            self.refresh_attention();
        }
        Ok(())
    }

    pub(super) fn confirm_input_desktop(&mut self) {
        let current = self.input_desktop.current();
        if self.desktop_ready_revision == Some(current.revision)
            || current.state != InputDesktopState::DefaultActive
            || !self.authority.allowed()
            || self.active.is_some()
            || !self.parallel.parked.is_empty()
            || self.viewport.busy()
            || self.viewport.manages_placement()
            || self.viewport.parked_cleanup_pending()
            || !self.audio.is_empty()
            || !self.microphone.is_empty()
            || self.broker_work.is_some()
            || self
                .input_broker
                .as_ref()
                .is_some_and(|b| !b.borrow().switch_ready())
            || !matches!(self.poll_cleanup(false), CleanupResult::Complete)
        {
            return;
        }
        self.desktop_ready_revision = Some(current.revision);
        self.refresh_attention();
        self.broadcast(ServerEvent::InputDesktopReady {
            revision: current.revision,
        });
        if self.desktop_authorized {
            // Readiness can change without any HWND event. Publish the newly
            // authorized roots even if no client sends another request.
            self.observe();
        }
    }

    pub(super) fn desktop_blocks(&mut self, connection: u64, request: &ControlRequest) -> bool {
        if self.ordinary_desktop_ready()
            || matches!(
                request.command,
                Command::Status
                    | Command::WindowsSessionStatus
                    | Command::ReturnLocal { .. }
                    | Command::ListApps
                    | Command::ListLaunchers
                    | Command::ListWindows
                    | Command::ListDisplays
                    | Command::Detach { .. }
                    | Command::StopAppAudio { .. }
                    | Command::StopMicrophone { .. }
            )
        {
            return false;
        }
        self.control_event(
            connection,
            ServerEvent::Error {
                request_id: request.id,
                attachment: control_error_attachment(&request.command),
                error: Self::failure(
                    ErrorCode::SessionUnavailable,
                    "the ordinary Windows input desktop is unavailable",
                ),
            },
        );
        true
    }
}
