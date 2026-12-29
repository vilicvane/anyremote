//! Remote text admission and joint keyboard/text cleanup in the native actor.
use super::*;
use anyremote_session::TextCommand;
use anyremote_text::{Failure as TextFailure, FailureKind};

impl Runtime {
    fn refresh_observation_for_text(&mut self, max_attempts: usize) -> Result<(), TextFailure> {
        for _ in 0..max_attempts {
            match self.require_observed() {
                Ok(()) => return Ok(()),
                Err(_) if self.window_revision_advanced() => {
                    // Focus handoffs and foreground transitions post WinEvents
                    // right as the client sends TextCommand::Open. Refresh the
                    // catalog cleanly rather than rejecting IME admission.
                    self.observe();
                }
                Err(error) => return Err(crate::text::platform_failure(error)),
            }
        }
        self.require_observed()
            .map_err(crate::text::platform_failure)
    }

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
                let attempts = if matches!(
                    command,
                    TextCommand::Open { .. } | TextCommand::OpenDesktop { .. }
                ) {
                    2
                } else {
                    1
                };
                if let Err(err) = self.refresh_observation_for_text(attempts) {
                    // An unrelated background WinEvent (e.g. hover card or tray
                    // tooltip) may advance `tracker.revision()` while opening a
                    // text lease on the already-active foreground root. Allow
                    // `Open`/`OpenDesktop`/`Apply` to proceed directly to live
                    // `target.snapshot_settled()` validation when catalog
                    // observation is healthy and the active view is intact.
                    let desktop_healthy = self
                        .active
                        .as_ref()
                        .is_some_and(|active| matches!(active.view, ViewResources::Desktop(_)))
                        && self.display_fault.is_none();
                    let tolerate_bg_churn = matches!(
                        command,
                        TextCommand::Open { .. }
                            | TextCommand::OpenDesktop { .. }
                            | TextCommand::Apply { .. }
                    ) && err.kind == FailureKind::Busy
                        && self.observation_recovery.is_none()
                        && self.catalog_fault.is_none()
                        && self.window_revision_advanced()
                        && (desktop_healthy || self.active_family_visually_unchanged());
                    if !tolerate_bg_churn {
                        return Err(err);
                    }
                }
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
                    let snapshot = target
                        .snapshot_settled()
                        .map_err(crate::text::control_failure)?;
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
                TextCommand::OpenDesktop {
                    window_id,
                    mapping_id,
                    input_revision,
                } => {
                    let ViewResources::Desktop(desktop_view) = &active.view else {
                        return Err(crate::text::failure(
                            FailureKind::Unavailable,
                            "desktop text requires an active desktop view",
                        ));
                    };
                    if *mapping_id == 0 || *input_revision == 0 {
                        return Err(crate::text::failure(
                            FailureKind::InvalidRequest,
                            "desktop text requires a presented frame and revision",
                        ));
                    }
                    if self.display_fault.is_some() {
                        return Err(crate::text::failure(
                            FailureKind::Unavailable,
                            "display observation is unavailable",
                        ));
                    }
                    let display_snapshot = desktop_view
                        .target
                        .snapshot()
                        .map_err(crate::text::control_failure)?;
                    let target = self
                        .catalog
                        .members
                        .get(window_id)
                        .filter(|member| member.role != WindowRole::Menu)
                        .map(|member| member.target.clone())
                        .ok_or_else(|| {
                            crate::text::failure(
                                FailureKind::StaleContext,
                                "desktop text target is outside the observed catalog",
                            )
                        })?;
                    let snapshot = target
                        .snapshot_settled()
                        .map_err(crate::text::control_failure)?;
                    if !snapshot.foreground
                        || !snapshot.enabled
                        || !snapshot.visible
                        || snapshot.minimized
                    {
                        return Err(crate::text::failure(
                            FailureKind::FocusLost,
                            "desktop text target must own native foreground focus",
                        ));
                    }
                    let bounds = display_snapshot.bounds;
                    let client = snapshot.client;
                    let intersects_display = client.left < bounds.right
                        && client.right > bounds.left
                        && client.top < bounds.bottom
                        && client.bottom > bounds.top;
                    if !intersects_display {
                        return Err(crate::text::failure(
                            FailureKind::StaleContext,
                            "desktop text target is outside the presented display",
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
            crate::diagnostic!(
                "text command rejected: attachment={} kind={:?} detail={}",
                request.attachment,
                failure.kind,
                failure.message
            );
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
        let is_desktop_owner =
            matches!(owner.target, anyremote_session::ViewTarget::Desktop { .. });
        let eligible_snapshot = self
            .active
            .as_ref()
            .filter(|active| active.identity == owner)
            .and_then(|_| match owner.target {
                anyremote_session::ViewTarget::Window { window_id, .. } => {
                    self.catalog.family(window_id).ok().and_then(|family| {
                        family
                            .iter()
                            .find(|member| {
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
                            .map(|member| member.snapshot.clone())
                    })
                }
                anyremote_session::ViewTarget::Desktop { .. } => self
                    .text
                    .target()
                    .and_then(|target| self.catalog.members.get(&target.id().value()))
                    .filter(|member| {
                        member.role != WindowRole::Menu
                            && member.snapshot.foreground
                            && member.snapshot.enabled
                            && member.snapshot.visible
                            && !member.snapshot.minimized
                            && self.text.matches_layout(&member.snapshot)
                    })
                    .map(|member| member.snapshot.clone()),
            });
        if let Some(snapshot) = eligible_snapshot {
            // Only wake the background TSF/UIA observer when this text target's
            // own native revisions changed; unrelated desktop WinEvents never
            // re-probe the target APP.
            let _ = self.text.refresh_if_observed_changed(&snapshot);
        } else if is_desktop_owner || self.thread_drag_retained() {
            // In Full Desktop mode (or during a retained same-thread drag),
            // switching foreground to another window retires only the previous
            // window's text lease without revoking the desktop keyboard lease.
            self.text.revoke(owner.id);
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
        if let Some(owner) = &poll.revoke_control
            && self.view_selection_from(owner.connection_id, owner.id)
        {
            self.reject_view_selection(Self::failure(
                ErrorCode::CleanupPending,
                "text operation failed during view selection",
            ));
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
            && !(poll.revoke_focus_lost_only
                && (self.thread_drag_retained()
                    || matches!(owner.target, anyremote_session::ViewTarget::Desktop { .. })))
        {
            self.release_view();
        }
        if let Some(owner) = poll.released
            && self.state.snapshot().lease
                == (LeaseState::Releasing {
                    attachment: owner.id,
                })
        {
            self.poll_cleanup(true);
        }
        if !self.text.has_lease() && (!self.authority.allowed() || self.clients.is_empty()) {
            self.text.release_profile_lease();
        }
    }
}
