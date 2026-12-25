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
        if let Some(active) = &self.active {
            self.last_ordinary_owner = Some(active.identity.connection_id);
        } else if let Some(parked) = self.parallel.parked.values().next() {
            self.last_ordinary_owner = Some(parked.identity.connection_id);
        }
        self.desktop_ready_revision = None;
        self.desktop_ready_announced = None;
        self.authority.invalidate_mode_permits();
        self.broadcast(ServerEvent::InputDesktopChanged {
            revision: snapshot.revision,
            state: snapshot.state,
        });
        self.assets.cancel(None, None);
        self.clipboard_exchange.cancel();
        self.sync_clipboard_sync_authority();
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
        let _ = self.release_retained_drag();
        self.retire_unsolicited(RetirementReason::Failure(error));
        if let Some(owner) = self.text.owner().cloned() {
            self.text.revoke(owner.id);
        }
        if snapshot.state == InputDesktopState::DefaultActive {
            self.refresh_asset_changes();
            self.refresh_attention();
        }
        self.sync_uac_target();
        Ok(())
    }

    pub(super) fn sync_uac_target(&mut self) {
        let desired = if !self.authority.allowed()
            || matches!(
                self.input_desktop.current().state,
                InputDesktopState::DefaultActive | InputDesktopState::AuthorityUnavailable
            ) {
            None
        } else if let Some(owner) = self
            .last_ordinary_owner
            .filter(|id| self.clients.contains_key(id))
        {
            Some(owner)
        } else {
            let mut unique_peer: Option<&str> = None;
            let mut ambiguous = false;
            let mut newest_conn: Option<u64> = None;
            for (&cid, client) in &self.clients {
                match unique_peer {
                    None => unique_peer = Some(client.peer.as_str()),
                    Some(prev) if prev == client.peer => {}
                    Some(_) => {
                        ambiguous = true;
                        break;
                    }
                }
                newest_conn = Some(newest_conn.map_or(cid, |cur| cur.max(cid)));
            }
            if ambiguous { None } else { newest_conn }
        };
        if *self.uac_target.borrow() != desired {
            let _ = self.uac_target.send(desired);
        }
    }

    pub(super) fn announced_ready_revision(&self) -> Option<u64> {
        self.desktop_ready_revision
            .filter(|&revision| self.desktop_ready_announced == Some(revision))
    }

    pub(super) fn confirm_input_desktop(&mut self) {
        let current = self.input_desktop.current();
        if self.announced_ready_revision() == Some(current.revision)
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
        if self.desktop_authorized {
            // Readiness can change without any HWND event. Publish surviving
            // and newly created roots before InputDesktopReady so client
            // DesktopResume sees the post-interruption catalog immediately.
            // Keep desktop_ready_revision set across observation_recovery so
            // subsequent observe() retries preserve the new desktop epoch while
            // withholding InputDesktopReady until observation seals cleanly.
            self.observe();
            if !self.ordinary_desktop_ready()
                || self.desktop_ready_revision != Some(current.revision)
            {
                return;
            }
            if self.observation_recovery.is_some() {
                return;
            }
        }
        self.desktop_ready_announced = Some(current.revision);
        self.refresh_attention();
        self.broadcast(ServerEvent::InputDesktopReady {
            revision: current.revision,
        });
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
