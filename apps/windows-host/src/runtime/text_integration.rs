//! Remote text admission and joint keyboard/text cleanup in the native actor.
use super::*;
use anyremote_session::TextCommand;
use anyremote_text::{Failure as TextFailure, FailureKind};

impl Runtime {
    pub(super) fn text_input(
        &mut self,
        connection: u64,
        request: &InputRequest,
        epoch: u64,
        command: &TextCommand,
    ) {
        let result = (|| -> Result<(), TextFailure> {
            request.validate().map_err(|error| {
                crate::text::failure(FailureKind::InvalidRequest, error.to_string())
            })?;
            self.state
                .attachment(connection, request.attachment)
                .map_err(|error| {
                    crate::text::failure(FailureKind::StaleContext, error.to_string())
                })?;
            if !matches!(command, TextCommand::Close { .. }) {
                if !self.authority.allowed() {
                    return Err(crate::text::failure(
                        FailureKind::StaleContext,
                        "Windows session authority was revoked",
                    ));
                }
                self.require_observed()
                    .map_err(crate::text::platform_failure)?;
            }
            let active = self
                .active
                .as_ref()
                .filter(|active| {
                    active.identity.id == request.attachment
                        && active.identity.connection_id == connection
                })
                .ok_or_else(|| {
                    crate::text::failure(FailureKind::StaleContext, "attachment is not active")
                })?;
            // Close is a release operation. It may revoke an in-flight request
            // after focus/epoch loss, but only for this exact text generation.
            if !matches!(command, TextCommand::Close { .. }) {
                self.state
                    .require_control(connection, request.attachment)
                    .map_err(|error| crate::text::failure(FailureKind::Busy, error.to_string()))?;
                let keyboard = active.view.keyboard_state();
                if !keyboard.synchronized || keyboard.epoch != epoch {
                    return Err(crate::text::failure(
                        FailureKind::StaleContext,
                        "text requires the acknowledged keyboard epoch",
                    ));
                }
            }
            match command {
                TextCommand::Open { window_id } => {
                    let members = self
                        .catalog
                        .family(active.identity.target.window_id().ok_or_else(|| {
                            crate::text::failure(
                                FailureKind::Unavailable,
                                "select an APP view to use its remote text service",
                            )
                        })?)
                        .map_err(crate::text::platform_failure)?;
                    let target = members
                        .iter()
                        .find(|member| {
                            member.target.id().value() == *window_id
                                && member.role != WindowRole::Menu
                        })
                        .map(|member| member.target.clone())
                        .ok_or_else(|| {
                            crate::text::failure(
                                FailureKind::StaleContext,
                                "text target is outside the authorized window family",
                            )
                        })?;
                    let snapshot = target.snapshot().map_err(crate::text::control_failure)?;
                    if !snapshot.foreground
                        || !snapshot.enabled
                        || !snapshot.visible
                        || snapshot.minimized
                    {
                        return Err(crate::text::failure(
                            FailureKind::FocusLost,
                            "text target must own native foreground focus",
                        ));
                    }
                    self.text
                        .open(active.identity.clone(), epoch, target, request.id)
                }
                _ => self
                    .text
                    .command(request.attachment, epoch, request.id, command),
            }
        })();
        if result.is_ok() && matches!(command, TextCommand::Apply { .. }) {
            // Apply is asynchronous: this records an admitted user operation,
            // not confirmation that the target APP has completed its edit.
            self.record_user_activity();
        }
        if let Err(failure) = result {
            self.input_event(
                connection,
                ServerEvent::TextResult {
                    request_id: request.id,
                    attachment: request.attachment,
                    generation: self.text.generation(request.attachment),
                    outcome: Err(failure),
                    cleanup: None,
                },
            );
        }
    }

    pub(super) fn observe_text(&mut self) {
        let Some(owner) = self.text.owner().cloned() else {
            return;
        };
        if self.text.closing() {
            return;
        }
        let eligible = self
            .active
            .as_ref()
            .is_some_and(|active| active.identity == owner)
            && owner.target.window_id().is_some_and(|window_id| {
                self.catalog.family(window_id).is_ok_and(|family| {
                    family.iter().any(|member| {
                        self.text
                            .target()
                            .is_some_and(|target| target.id() == member.target.id())
                            && member.role != WindowRole::Menu
                            && member.snapshot.foreground
                            && member.snapshot.enabled
                            && member.snapshot.visible
                            && !member.snapshot.minimized
                            && self.text.matches_layout(&member.snapshot)
                    })
                })
            });
        if eligible {
            // Native layout/focus events trigger a coalesced read. Publishing a
            // read completion alone never schedules another read on a static APP.
            self.text.refresh();
        } else if self
            .active
            .as_ref()
            .is_some_and(|active| active.identity.id == owner.id)
        {
            self.release_view();
        } else {
            self.text.revoke(owner.id);
        }
    }

    pub(super) fn poll_text(&mut self) {
        let poll = self.text.poll();
        for output in poll.outputs {
            self.input_event(output.connection, output.event);
        }
        if let Some(owner) = poll.revoke_control
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.identity == owner)
            && self.state.snapshot().lease
                == (LeaseState::Held {
                    attachment: owner.id,
                })
        {
            self.release_view();
        }
        let Some(owner) = poll.released else {
            return;
        };
        if self.state.snapshot().lease
            != (LeaseState::Releasing {
                attachment: owner.id,
            })
        {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.identity.id == owner.id)
        {
            // This repeats only native cleanup that previously failed; with no
            // remaining owned keys it performs no synthetic UP. The new mapping
            // floor is issued only after both resource owners confirm release.
            self.release_view();
        } else {
            match InputController::recover_pending() {
                Ok(()) => {
                    if let Err(error) = self.state.confirm_released(owner.id) {
                        eprintln!("text cleanup lease confirmation: {error:#}");
                    }
                    self.lease_changed();
                }
                Err(error) => {
                    eprintln!("keyboard cleanup remains pending after text cleanup: {error:#}")
                }
            }
        }
    }

    /// Network and native input have already been retired. Drain text cleanup
    /// with one bounded event wait; a hung APP cannot make host exit unbounded.
    pub(super) fn finish_text(&mut self) {
        let Some(owner) = self.text.owner().cloned() else {
            return;
        };
        self.text.revoke(owner.id);
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.text.owner().is_some() && Instant::now() < deadline {
            self.poll_text();
            let Some(event) = self.text.event() else {
                break;
            };
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u32::MAX as u128) as u32;
            // SAFETY: the session retains its event throughout the wait. We
            // remain on the host apartment and dispatch only its own messages.
            unsafe {
                if MsgWaitForMultipleObjectsEx(
                    Some(&[event]),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                ) == WAIT_FAILED
                {
                    break;
                }
                for _ in 0..64 {
                    let mut message = MSG::default();
                    if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    DispatchMessageW(&message);
                }
            }
        }
        if self.text.owner().is_some() {
            eprintln!(
                "remote text cleanup remains unconfirmed at host shutdown; owner revocation remains signalled"
            );
        }
    }
}
