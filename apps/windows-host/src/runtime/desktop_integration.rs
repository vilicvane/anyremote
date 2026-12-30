//! Explicit local desktop grants and display-lifetime admission.
use super::*;
use anyremote_windows_control::DisplaySnapshot;

pub(super) fn info(snapshot: &DisplaySnapshot) -> DisplayInfo {
    DisplayInfo {
        display_id: snapshot.id.value(),
        name: snapshot.device_name.clone(),
        revision: snapshot.revision,
        bounds: [
            snapshot.bounds.left,
            snapshot.bounds.top,
            snapshot.bounds.right,
            snapshot.bounds.bottom,
        ],
        dpi: snapshot.dpi[0],
        primary: snapshot.primary,
    }
}

impl Runtime {
    pub(super) fn desktop_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        match request.command {
            Command::ListDisplays => {
                self.observe_displays(true);
                self.control_event(
                    connection,
                    ServerEvent::Displays {
                        request_id: request.id,
                        displays: self.announced_displays.clone(),
                    },
                );
            }
            Command::AttachDesktop { display_id } => {
                ensure!(
                    self.desktop_authorized,
                    "desktop access was not authorized locally; start the host with --desktop"
                );
                self.observe_displays(true);
                ensure!(
                    self.display_fault.is_none(),
                    "display observation is unavailable"
                );
                self.prepare_attach()?;
                self.worker = self.media_routes.acquire()?;
                let target = self
                    .display_targets
                    .iter()
                    .find(|target| target.id().value() == display_id)
                    .context("unknown or retired display ID")?
                    .clone();
                let snapshot = target.snapshot()?;
                if self.input_broker.is_some() {
                    self.begin_broker_bind(connection, request.id, target, snapshot)?;
                    self.sync_text_profile_lease();
                    return Ok(true);
                }
                let display = info(&snapshot);
                let mut input = DesktopInputController::new(target.clone(), &self.tracker)?;
                input.enable_data_drags();
                let identity = self
                    .state
                    .attach(connection, ViewTarget::Desktop { display_id })?;
                let stream = match DesktopStream::new(
                    identity.clone(),
                    &target,
                    self.worker.clone(),
                    self.diagnostics,
                ) {
                    Ok(stream) => stream,
                    Err(error) => {
                        self.state.detach(connection, identity.id)?;
                        return Err(error);
                    }
                };
                self.active = Some(ActiveAttachment {
                    identity: identity.clone(),
                    view: ViewResources::Desktop(Box::new(DesktopView {
                        target,
                        input: DesktopInputOwner::Local(Box::new(input)),
                        stream,
                    })),
                });
                self.media_routes.bind(identity.id, &self.worker)?;
                self.sync_text_profile_lease();
                self.advance_input_scene("desktop attachment committed");
                self.control_event(
                    connection,
                    ServerEvent::Attached {
                        request_id: request.id,
                        attachment: identity,
                        view: ViewInfo::Desktop(display),
                        selected: true,
                    },
                );
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn observe_displays(&mut self, force: bool) {
        let changed = self.displays.take_changed();
        if changed {
            self.advance_input_scene("display topology notification");
        }
        if changed {
            // A legacy HWND can keep its application DPI and client geometry
            // through a display scale change. Republish its monitor DPI too.
            self.display_generation = self.display_generation.wrapping_add(1);
            self.observed = 0;
            if self.viewport.restoring() {
                self.poll_cleanup(true);
            }
        }
        if !self.desktop_authorized {
            if force || changed {
                if let Ok(targets) = self.displays.refresh() {
                    self.display_targets = targets;
                    self.display_fault = None;
                } else {
                    self.display_targets.clear();
                }
            }
            return;
        }
        let now = Instant::now();
        let retry_due = self
            .display_recovery
            .as_ref()
            .is_some_and(|r| now >= r.next);
        if !force && !changed && !retry_due {
            return;
        }
        let observation = (|| -> Result<_> {
            let targets = self.displays.refresh()?;
            let displays = targets
                .iter()
                .map(|target| target.snapshot().map(|snapshot| info(&snapshot)))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok((targets, displays))
        })();
        match observation {
            Ok((targets, displays)) => {
                // Display removal, replacement or topology change retires the
                // old lifetime. Never rebind an old mapping to a new monitor.
                let stale = self
                    .active
                    .as_ref()
                    .is_some_and(|active| match &active.view {
                        ViewResources::Desktop(view) => view.target.validate().is_err(),
                        ViewResources::Window(_) => false,
                    });
                if stale {
                    self.retire_unsolicited(RetirementReason::SourceClosed);
                }
                self.display_targets = targets;
                self.display_fault = None;
                self.display_recovery = None;
                if self.announced_displays != displays {
                    if !changed {
                        self.display_generation = self.display_generation.wrapping_add(1);
                        self.observed = 0;
                        self.advance_input_scene("display topology changed");
                    }
                    self.announced_displays = displays.clone();
                    self.broadcast(ServerEvent::DisplaysChanged { displays });
                }
            }
            Err(error) => {
                // Reconfiguration can race enumeration without another display
                // notification. Retry only for one second; ordinary input and
                // successful observation remain event-driven.
                let terminal = matches!(
                    error.downcast_ref::<anyremote_windows_control::Error>(),
                    Some(
                        anyremote_windows_control::Error::Closed
                            | anyremote_windows_control::Error::ObservationLost
                    )
                );
                if terminal
                    || !self
                        .display_recovery
                        .get_or_insert_with(|| ObservationRecovery::new(now))
                        .retry(now)
                {
                    self.display_recovery = None;
                }
                let failure = Self::failure(ErrorCode::Platform, error);
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| matches!(active.view, ViewResources::Desktop(_)))
                {
                    self.retire_unsolicited(RetirementReason::Failure(failure.clone()));
                }
                self.display_targets.clear();
                if !self.announced_displays.is_empty() {
                    self.announced_displays.clear();
                    self.broadcast(ServerEvent::DisplaysChanged {
                        displays: Vec::new(),
                    });
                }
                if self.display_fault.as_ref() != Some(&failure) {
                    self.broadcast(ServerEvent::Fault {
                        attachment: None,
                        error: failure.clone(),
                    });
                }
                self.display_fault = Some(failure);
            }
        }
    }
}
