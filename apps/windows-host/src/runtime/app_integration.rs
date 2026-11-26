use super::*;

impl Runtime {
    pub(super) fn app_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        if !matches!(
            request.command,
            Command::ListLaunchers
                | Command::ListApps
                | Command::LaunchApp { .. }
                | Command::CloseApp { .. }
        ) {
            return Ok(false);
        }
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        // Completion-port packets are hints and may be lost. An explicit APP
        // query or operation refreshes native job facts even without a wake.
        self.observe_apps(true);
        match &request.command {
            Command::ListLaunchers => self.control_event(
                connection,
                ServerEvent::Launchers {
                    request_id: request.id,
                    launchers: self.applications.launchers(),
                    launcher_icons: true,
                },
            ),
            Command::ListApps => self.control_event(
                connection,
                ServerEvent::Apps {
                    request_id: request.id,
                    apps: self.applications.apps(),
                },
            ),
            Command::LaunchApp { launcher_id } => {
                ensure!(
                    self.application_fault.is_none(),
                    "APP lifecycle observation is unavailable"
                );
                if !self.applications.has_launcher(launcher_id) {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::UnknownLauncher,
                                "unknown configured launcher",
                            ),
                        },
                    );
                    return Ok(true);
                }
                let id = self.catalog.reserve_managed()?;
                let app = match self.applications.launch(id, launcher_id) {
                    Ok(app) => app,
                    Err(error) => {
                        self.catalog.retire_managed(id);
                        return Err(error);
                    }
                };
                self.control_event(
                    connection,
                    ServerEvent::AppLaunched {
                        request_id: request.id,
                        app: app.clone(),
                    },
                );
                self.broadcast(ServerEvent::AppChanged { app });
                self.observe_apps(true);
                self.observed = 0;
                self.observe();
            }
            Command::CloseApp { app_id } => {
                if !self.applications.contains(*app_id) {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(ErrorCode::UnknownApp, "unknown managed APP"),
                        },
                    );
                    return Ok(true);
                }
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| match a.identity.target {
                        ViewTarget::Window {
                            app_id: active_app, ..
                        } => active_app == *app_id,
                        ViewTarget::Desktop { .. } => true,
                    })
                {
                    // A desktop can currently own input in the APP being closed.
                    // Release before its windows disappear or change foreground.
                    let cleanup = self.release_view();
                    ensure!(
                        matches!(cleanup, CleanupResult::Complete),
                        "input/text cleanup is pending; retry close after cleanup"
                    );
                }
                self.require_observed()?;
                ensure!(
                    self.catalog
                        .members
                        .values()
                        .any(|m| m.app_id == *app_id && m.role == WindowRole::Independent),
                    "APP has no closable window; its processes remain running"
                );
                // Request ordinary native close; save prompts and rejection stay
                // visible. No process termination and no synthetic confirmation.
                for member in self
                    .catalog
                    .members
                    .values()
                    .filter(|m| m.app_id == *app_id && m.role == WindowRole::Independent)
                {
                    member.target.validate()?;
                    // SAFETY: strong tracked identity was checked immediately
                    // before this asynchronous request to the authorized root.
                    unsafe {
                        PostMessageW(
                            Some(member.target.hwnd()),
                            WM_CLOSE,
                            windows::Win32::Foundation::WPARAM(0),
                            windows::Win32::Foundation::LPARAM(0),
                        )?;
                    }
                }
                let app = self.applications.request_close(*app_id)?;
                self.control_event(
                    connection,
                    ServerEvent::AppCloseRequested {
                        request_id: request.id,
                        app: app.clone(),
                    },
                );
                self.broadcast(ServerEvent::AppChanged { app });
            }
            _ => unreachable!(),
        }
        Ok(true)
    }

    pub(super) fn observe_apps(&mut self, force: bool) {
        let result = (|| -> Result<()> {
            let observation = self
                .applications
                .observe(force || self.observed != self.tracker.revision())?;
            for (id, members) in observation.members {
                if self.catalog.update_managed(id, members)? {
                    self.observed = 0;
                }
            }
            for (app_id, exit_code) in observation.exited {
                self.catalog.retire_managed(app_id);
                self.observed = 0;
                self.broadcast(ServerEvent::AppExited { app_id, exit_code });
            }
            Ok(())
        })();
        if let Err(error) = result {
            let failure = Self::failure(ErrorCode::Platform, error);
            if self.application_fault.as_ref() != Some(&failure) {
                self.retire_parallel(None, RetirementReason::Failure(failure.clone()));
                self.broadcast(ServerEvent::Fault {
                    attachment: None,
                    error: failure.clone(),
                });
                self.retire_unsolicited(RetirementReason::Failure(failure.clone()));
            }
            self.application_fault = Some(failure);
        } else {
            self.application_fault = None;
        }
    }
}
