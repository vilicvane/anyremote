use super::*;
use crate::applications::HandoffTarget;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

/// Bounded wait for a single-instance GUI or packaged launcher shim (e.g.
/// Explorer, VS Code, Edge, Notepad++, Windows Terminal `wt.exe`) to hand off
/// to a running or Packaged-COM-activated GUI process of the same identity.
const HANDOFF_WINDOW_DEADLINE: Duration = Duration::from_millis(5_000);
/// Grace period after shim exit before adopting an existing foregrounded window
/// when the single-instance target reuses one window instead of opening a new one.
const HANDOFF_EXISTING_FALLBACK: Duration = Duration::from_millis(1_800);

pub(super) struct LaunchHandoff {
    info: anyremote_session::AppInfo,
    target: HandoffTarget,
    prior_windows: HashSet<u64>,
    saw_fresh_target_window: bool,
    exited_at: Option<Instant>,
    exit_code: Option<u32>,
    deadline: Option<Instant>,
    console_handoff_deadline: Option<Instant>,
}

pub(super) struct StagedLaunchHandoff {
    app_id: u64,
    window_id: u64,
    prior_handoff_app: Option<u64>,
}

#[derive(Default)]
pub(super) struct StagedLaunchHandoffs {
    superseded: Vec<u64>,
    adopted: Vec<StagedLaunchHandoff>,
    fresh_seen: Vec<u64>,
}

pub(super) struct ElevatingLaunch {
    info: anyremote_session::AppInfo,
    handoff_target: Option<HandoffTarget>,
    prior_windows: HashSet<u64>,
    receiver: std::sync::mpsc::Receiver<crate::applications::ElevatedOutcome>,
    ready_outcome: Option<crate::applications::ElevatedOutcome>,
}

pub(super) struct PendingLaunch {
    pub(super) connection: u64,
    request: ControlRequest,
    desktop_revision: u64,
    deadline: Instant,
    pub(super) next: Instant,
}

impl Runtime {
    pub(super) fn close_mapped_root(
        &mut self,
        connection: u64,
        request_id: RequestId,
        attachment: u64,
    ) -> Result<()> {
        ensure!(
            self.authority.allowed() && self.ordinary_desktop_ready(),
            "window control unavailable"
        );
        let id = self
            .state
            .attachment(connection, attachment)?
            .target
            .window_id()
            .context("close requires a window")?;
        self.require_observed()?;
        let target = &self
            .catalog
            .members
            .get(&id)
            .filter(|m| m.role == WindowRole::Independent)
            .context("mapped independent window no longer available")?
            .target;
        let root = target.snapshot()?;
        ensure!(
            root.enabled && root.visible,
            "mapped window is disabled or hidden"
        );
        target.validate()?;
        // SAFETY: the live connection owns this exact tracked root. The recipient
        // can prompt, ignore or defer closing, and its attachment stays alive.
        unsafe {
            PostMessageW(
                Some(target.hwnd()),
                WM_CLOSE,
                Default::default(),
                Default::default(),
            )
        }?;
        self.control_event(
            connection,
            ServerEvent::WindowCloseRequested {
                request_id,
                attachment,
            },
        );
        Ok(())
    }

    pub(super) fn close_catalog_window(
        &mut self,
        connection: u64,
        request_id: RequestId,
        window_id: u64,
    ) -> Result<()> {
        ensure!(
            self.authority.allowed() && self.ordinary_desktop_ready(),
            "window control unavailable"
        );
        self.require_observed()?;
        let target = &self
            .catalog
            .members
            .get(&window_id)
            .filter(|m| m.role == WindowRole::Independent)
            .context("independent window no longer available")?
            .target;
        let root = target.snapshot()?;
        ensure!(
            root.enabled && (root.visible || root.minimized),
            "window is disabled or hidden"
        );
        target.validate()?;
        // SAFETY: the live authorized session targets an independent catalog
        // window. Sending WM_CLOSE requests normal close and lets the app
        // prompt, defer, or decline without terminating its process.
        unsafe {
            PostMessageW(
                Some(target.hwnd()),
                WM_CLOSE,
                Default::default(),
                Default::default(),
            )
        }?;
        crate::diagnostic!(
            "catalog_window_close window_id={window_id} hwnd=0x{:X}",
            target.hwnd().0 as usize
        );
        self.control_event(
            connection,
            ServerEvent::CatalogWindowCloseRequested {
                request_id,
                window_id,
            },
        );
        Ok(())
    }

    pub(super) fn app_control(
        &mut self,
        connection: u64,
        request: &ControlRequest,
    ) -> Result<bool> {
        if !matches!(
            request.command,
            Command::ListLaunchers
                | Command::SearchApplications { .. }
                | Command::ListApps
                | Command::LaunchApp { .. }
                | Command::LaunchExecutable { .. }
                | Command::CloseApp { .. }
        ) {
            return Ok(false);
        }
        ensure!(
            self.clients.contains_key(&connection),
            "connection is retired"
        );
        match &request.command {
            Command::ListLaunchers => self.control_event(
                connection,
                ServerEvent::Launchers {
                    request_id: request.id,
                    launchers: self.applications.launchers(),
                    launcher_icons: true,
                    app_search: self.applications.app_search_enabled(),
                    launch_by_path: self.applications.launch_by_path_enabled(),
                },
            ),
            Command::SearchApplications { query } => {
                if !self.applications.app_search_enabled() {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "application search was not granted locally",
                            ),
                        },
                    );
                    return Ok(true);
                }
                // Search only the locally prepared launcher inventory. It does
                // not enumerate the system or refresh native APP jobs here.
                let (applications, truncated) = self.applications.search(query)?;
                self.control_event(
                    connection,
                    ServerEvent::ApplicationSearchResults {
                        request_id: request.id,
                        applications,
                        truncated,
                    },
                );
            }
            Command::ListApps => {
                // Completion-port packets are hints and may be lost. Explicit
                // lifecycle queries refresh actual job facts without a wake.
                self.observe_apps(true);
                let mut apps = self.applications.apps();
                for info in self.handoff_adopted_apps.values() {
                    if !apps.iter().any(|a| a.app_id == info.app_id) && apps.len() < 64 {
                        apps.push(info.clone());
                    }
                }
                for handoff in self.launch_handoffs.values() {
                    if handoff.exited_at.is_some()
                        && !apps.iter().any(|a| a.app_id == handoff.info.app_id)
                        && apps.len() < 64
                    {
                        apps.push(handoff.info.clone());
                    }
                }
                for elevating in self.elevating_launches.values() {
                    if !apps.iter().any(|a| a.app_id == elevating.info.app_id) && apps.len() < 64 {
                        apps.push(elevating.info.clone());
                    }
                }
                self.control_event(
                    connection,
                    ServerEvent::Apps {
                        request_id: request.id,
                        apps,
                    },
                );
            }
            Command::LaunchApp {
                launcher_id,
                workspace,
            } => {
                self.applications.sync_installed();
                if !self.applications.has_launcher(launcher_id) {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(ErrorCode::UnknownLauncher, "unknown launcher ID"),
                        },
                    );
                    return Ok(true);
                }
                if workspace.is_some() {
                    self.begin_workspace_launch(connection, request)?;
                    return Ok(true);
                }
                self.launch_managed_app(
                    connection,
                    request.id,
                    crate::applications::LaunchSource::Launcher(launcher_id),
                )?;
            }
            Command::LaunchExecutable { path, workspace } => {
                if !self.applications.launch_by_path_enabled() {
                    self.control_event(
                        connection,
                        ServerEvent::Error {
                            request_id: request.id,
                            attachment: None,
                            error: Self::failure(
                                ErrorCode::Unavailable,
                                "launching executable paths was not granted locally",
                            ),
                        },
                    );
                    return Ok(true);
                }
                if workspace.is_some() {
                    self.begin_workspace_launch(connection, request)?;
                    return Ok(true);
                }
                self.launch_managed_app(
                    connection,
                    request.id,
                    crate::applications::LaunchSource::Path(path),
                )?;
            }
            Command::CloseApp { app_id } => {
                self.observe_apps(true);
                if !self.applications.contains(*app_id)
                    && !self.handoff_adopted_apps.contains_key(app_id)
                {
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
                let app = if self.applications.contains(*app_id) {
                    self.applications.request_close(*app_id)?
                } else {
                    let adopted = self
                        .handoff_adopted_apps
                        .get_mut(app_id)
                        .context("unknown managed APP")?;
                    adopted.state = anyremote_session::AppState::CloseRequested;
                    adopted.clone()
                };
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

    fn begin_workspace_launch(&mut self, connection: u64, request: &ControlRequest) -> Result<()> {
        ensure!(
            self.workspace_launch.is_none(),
            "another application is waiting for its displays"
        );
        let now = Instant::now();
        ensure!(
            self.has_workspace_displays(),
            "exclusive display workspace unavailable"
        );
        let pending = PendingLaunch {
            desktop_revision: self
                .desktop_ready_revision
                .context("launch desktop unavailable")?,
            connection,
            request: request.clone(),
            deadline: now + viewport::CHANGE_TIMEOUT,
            next: now,
        };
        self.try_workspace_launch(pending)
    }

    pub(super) fn advance_workspace_launch(&mut self) {
        if !self
            .workspace_launch
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.next)
        {
            return;
        }
        let pending = self.workspace_launch.take().expect("due workspace launch");
        let connection = pending.connection;
        let request_id = pending.request.id;
        if let Err(error) = self.try_workspace_launch(pending) {
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id,
                    attachment: None,
                    error: Self::failure(control_error_code(&error), error),
                },
            );
        }
    }

    fn try_workspace_launch(&mut self, mut pending: PendingLaunch) -> Result<()> {
        let now = Instant::now();
        ensure!(
            now < pending.deadline,
            "timed out waiting for launch display DPI"
        );
        ensure!(
            self.clients.contains_key(&pending.connection)
                && self.authority.allowed()
                && self.ordinary_desktop_ready()
                && self.desktop_ready_revision == Some(pending.desktop_revision),
            "launch authority retired"
        );
        let state = self.state.snapshot();
        ensure!(
            !matches!(state.lease, LeaseState::Releasing { .. })
                && state
                    .attachments
                    .iter()
                    .all(|a| a.connection_id == pending.connection)
                && self
                    .active
                    .as_ref()
                    .and_then(ActiveAttachment::input_snapshot)
                    .is_none_or(|s| s.buttons.is_empty() && s.keyboard.pressed.is_empty()),
            "workspace is busy with another view or input"
        );
        let (source, workspace) = match &pending.request.command {
            Command::LaunchApp {
                launcher_id,
                workspace: Some(w),
            } => (crate::applications::LaunchSource::Launcher(launcher_id), w),
            Command::LaunchExecutable {
                path,
                workspace: Some(w),
            } => (crate::applications::LaunchSource::Path(path), w),
            _ => unreachable!("workspace launch"),
        };
        let prepare = if self.viewport.busy() {
            Err(anyremote_windows_control::Error::StateChanged.into())
        } else {
            self.confirm_workspace_displays(pending.connection, workspace)
                .map(|_| ())
        };
        if let Err(error) = prepare {
            if !viewport::transient_observation(&error) {
                return Err(error);
            }
            // Windows can publish the new monitor bounds and DPI on separate turns.
            // Retry only the display readback, before allocating an app or creating a process.
            pending.next = (now + Duration::from_millis(25)).min(pending.deadline);
            self.workspace_launch = Some(pending);
            return Ok(());
        }
        self.launch_managed_app(pending.connection, pending.request.id, source)
    }

    fn launch_managed_app(
        &mut self,
        connection: u64,
        request: RequestId,
        source: crate::applications::LaunchSource<'_>,
    ) -> Result<()> {
        self.observe_apps(true);
        ensure!(
            self.application_fault.is_none(),
            "APP lifecycle observation is unavailable"
        );
        let prior_windows: HashSet<u64> = self
            .catalog
            .members
            .iter()
            .filter(|(_, m)| m.role == WindowRole::Independent)
            .map(|(&w_id, _)| w_id)
            .collect();
        let handoff_target = self
            .desktop_authorized
            .then(|| self.applications.handoff_target(&source))
            .flatten();
        let id = self.catalog.reserve_managed()?;
        let outcome = match self.applications.launch_or_elevate(
            id,
            source,
            self.elevating_launches.len(),
            self.thread_id,
            WAKE,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.catalog.retire_managed(id);
                return Err(error);
            }
        };
        let app = match outcome {
            crate::applications::LaunchOutcome::Launched(app) => {
                if let Some(target) = handoff_target {
                    let console_handoff_deadline = is_console_handoff_target(&target)
                        .then(|| Instant::now() + HANDOFF_WINDOW_DEADLINE);
                    self.launch_handoffs.insert(
                        id,
                        LaunchHandoff {
                            info: app.clone(),
                            target,
                            prior_windows,
                            saw_fresh_target_window: false,
                            exited_at: None,
                            exit_code: None,
                            deadline: None,
                            console_handoff_deadline,
                        },
                    );
                }
                app
            }
            crate::applications::LaunchOutcome::Elevating(pending) => {
                self.last_ordinary_owner = Some(connection);
                // See project-memory Record 93: emit Starting immediately so the
                // client acknowledges the request before WinSta0\Winlogon suspends
                // ordinary desktop authority, then report Running or exit 1223
                // after the remote UAC prompt completes.
                let starting = anyremote_session::AppInfo {
                    app_id: id,
                    launcher_id: pending.launcher_id,
                    label: pending.label,
                    process_id: None,
                    state: anyremote_session::AppState::Starting,
                };
                self.elevating_launches.insert(
                    id,
                    ElevatingLaunch {
                        info: starting.clone(),
                        handoff_target,
                        prior_windows,
                        receiver: pending.receiver,
                        ready_outcome: None,
                    },
                );
                starting
            }
        };
        let workspace_origin = self.workspace_origin();
        self.control_event(
            connection,
            ServerEvent::AppLaunched {
                request_id: request,
                app: app.clone(),
                workspace_origin,
            },
        );
        self.broadcast(ServerEvent::AppChanged { app });
        self.observe_apps(true);
        self.observed = 0;
        self.observe();
        self.advance_launch_handoffs();
        Ok(())
    }

    pub(super) fn advance_elevating_launches(&mut self) {
        if self.elevating_launches.is_empty() {
            return;
        }
        for pending in self.elevating_launches.values_mut() {
            if pending.ready_outcome.is_none()
                && let Ok(outcome) = pending.receiver.try_recv()
            {
                pending.ready_outcome = Some(outcome);
            }
        }
        let ids: Vec<u64> = self
            .elevating_launches
            .iter()
            .filter_map(|(&id, p)| p.ready_outcome.is_some().then_some(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut started_any = false;
        for app_id in ids {
            let needs_ordinary_ready = matches!(
                self.elevating_launches
                    .get(&app_id)
                    .and_then(|p| p.ready_outcome.as_ref()),
                Some(crate::applications::ElevatedOutcome::Started(_))
            );
            if needs_ordinary_ready && self.authority.allowed() && !self.ordinary_desktop_ready() {
                continue;
            }
            let Some(mut finished) = self.elevating_launches.remove(&app_id) else {
                continue;
            };
            let Some(outcome) = finished.ready_outcome.take() else {
                continue;
            };
            match outcome {
                crate::applications::ElevatedOutcome::Cancelled => {
                    self.catalog.retire_managed(app_id);
                    self.broadcast(ServerEvent::AppExited {
                        app_id,
                        exit_code: Some(windows::Win32::Foundation::ERROR_CANCELLED.0),
                    });
                }
                crate::applications::ElevatedOutcome::Failed(error) => {
                    crate::diagnostic!("elevated APP launch failed: {error:#}");
                    self.catalog.retire_managed(app_id);
                    self.broadcast(ServerEvent::AppExited {
                        app_id,
                        exit_code: Some(1),
                    });
                }
                crate::applications::ElevatedOutcome::Started(lease) => {
                    if !self.authority.allowed() {
                        self.catalog.retire_managed(app_id);
                        self.broadcast(ServerEvent::AppExited {
                            app_id,
                            exit_code: None,
                        });
                        continue;
                    }
                    let remaining = self.elevating_launches.len();
                    match self.applications.complete_elevated(
                        app_id,
                        remaining,
                        finished.info.launcher_id,
                        finished.info.label,
                        lease,
                    ) {
                        Ok((app, has_process)) => {
                            if let Some(target) = finished.handoff_target {
                                let now = Instant::now();
                                let console_handoff_deadline = (has_process
                                    && is_console_handoff_target(&target))
                                .then_some(now + HANDOFF_WINDOW_DEADLINE);
                                self.launch_handoffs.insert(
                                    app_id,
                                    LaunchHandoff {
                                        info: app.clone(),
                                        target,
                                        prior_windows: finished.prior_windows,
                                        saw_fresh_target_window: false,
                                        exited_at: (!has_process).then_some(now),
                                        exit_code: (!has_process).then_some(0),
                                        deadline: (!has_process)
                                            .then_some(now + HANDOFF_WINDOW_DEADLINE),
                                        console_handoff_deadline,
                                    },
                                );
                            }
                            self.broadcast(ServerEvent::AppChanged { app });
                            started_any = true;
                        }
                        Err(error) => {
                            crate::diagnostic!("adopt elevated APP failed: {error:#}");
                            self.catalog.retire_managed(app_id);
                            self.broadcast(ServerEvent::AppExited {
                                app_id,
                                exit_code: Some(1),
                            });
                        }
                    }
                }
            }
        }
        if started_any {
            self.observe_apps(true);
            self.observed = 0;
            self.observe();
            self.advance_launch_handoffs();
        }
    }

    pub(super) fn observe_apps(&mut self, force: bool) {
        let result = (|| -> Result<()> {
            let observation = self.applications.observe(
                force
                    || self.observed != self.tracker.revision()
                    || self.observation_recovery.is_some(),
            )?;
            for (id, members) in observation.members {
                if self.catalog.update_managed(id, members)? {
                    self.observed = 0;
                }
            }
            for (app_id, exit_code) in observation.exited {
                let job_created_window = self
                    .catalog
                    .members
                    .values()
                    .any(|m| m.app_id == app_id && is_handoff_candidate_root(m));
                if self.desktop_authorized
                    && !job_created_window
                    && let Some(handoff) = self.launch_handoffs.get_mut(&app_id)
                    && allows_handoff_on_exit(&handoff.target, exit_code)
                {
                    let now = Instant::now();
                    handoff.exited_at = Some(now);
                    handoff.exit_code = exit_code;
                    handoff.deadline = Some(now + HANDOFF_WINDOW_DEADLINE);
                    self.observed = 0;
                    continue;
                }
                self.launch_handoffs.remove(&app_id);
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

    pub(super) fn launch_handoff_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        self.launch_handoffs
            .values()
            .filter_map(|handoff| {
                if let Some(deadline) = handoff.deadline {
                    let fallback = handoff
                        .exited_at
                        .map(|exited| exited + HANDOFF_EXISTING_FALLBACK)
                        .filter(|&at| at > now && at < deadline);
                    return Some(fallback.unwrap_or(deadline));
                }
                handoff.console_handoff_deadline.filter(|&d| d > now)
            })
            .min()
    }

    /// Stages fresh single-instance and console handoff adoptions onto an
    /// uncommitted catalog observation BEFORE `WindowOpened` is broadcast,
    /// preventing client auto-mapping from claiming a brand-new window under
    /// a transient desktop `app_id` and forcing a fallback onto an older window.
    /// Mutates only `observation`; all `Runtime`/`Catalog` mutations occur in
    /// [`Self::commit_staged_launch_handoffs`] after the revision fence.
    pub(super) fn stage_launch_handoffs_in_observation(
        &self,
        observation: &mut crate::family::Observation,
        mapped: &HashSet<u64>,
    ) -> Result<StagedLaunchHandoffs> {
        let mut staged = StagedLaunchHandoffs::default();
        if self.launch_handoffs.is_empty()
            || !self.desktop_authorized
            || !self.authority.allowed()
            || !self.ordinary_desktop_ready()
        {
            return Ok(staged);
        }

        let now = Instant::now();
        let mut app_ids: Vec<u64> = self.launch_handoffs.keys().copied().collect();
        app_ids.sort_unstable();

        let mut remaining = Vec::with_capacity(app_ids.len());
        for app_id in app_ids {
            if observation
                .members()
                .values()
                .any(|m| m.app_id == app_id && is_handoff_candidate_root(m))
            {
                staged.superseded.push(app_id);
            } else {
                remaining.push(app_id);
            }
        }

        let mut claimed_windows = HashSet::new();
        let mut staged_apps = HashSet::new();
        for app_id in remaining {
            let Some(handoff) = self.launch_handoffs.get(&app_id) else {
                continue;
            };
            let check_console = handoff.exited_at.is_none()
                && handoff
                    .console_handoff_deadline
                    .is_some_and(|deadline| now < deadline);

            let mut fresh_candidate: Option<(bool, bool, u64, Option<u64>)> = None;
            let mut saw_fresh = false;
            for (&window_id, member) in observation.members() {
                if !is_handoff_candidate_root(member)
                    || !(member.snapshot.visible || member.snapshot.minimized)
                    || member.app_id == app_id
                    || handoff.prior_windows.contains(&window_id)
                {
                    continue;
                }
                let matches_target = window_matches_handoff_target(member, &handoff.target);
                let matches_console = !matches_target
                    && check_console
                    && window_matches_default_terminal_host(member);
                if !matches_target && !matches_console {
                    continue;
                }
                // A multi-process app can spawn a child GUI process inside its
                // own managed Job between `observe_apps` and `discover()`. Never
                // detach the Job as an external handoff: if `Catalog` has not
                // synced that Job PID yet, bail with `StateChanged` so the next
                // tick's `observe_apps` picks it up; if `Catalog` ALREADY knows
                // the PID and deliberately declined this window as the managed
                // root, skip it without looping `StateChanged`.
                if handoff.exited_at.is_none()
                    && self.member_in_managed_job(app_id, member, &handoff.target, matches_console)
                {
                    if !self.catalog_managed_contains_member(
                        app_id,
                        member,
                        &handoff.target,
                        matches_console,
                    ) {
                        return Err(anyremote_windows_control::Error::StateChanged.into());
                    }
                    continue;
                }

                saw_fresh = true;
                if mapped.contains(&window_id) || claimed_windows.contains(&window_id) {
                    continue;
                }
                let prior_handoff_app = self
                    .handoff_adopted_apps
                    .contains_key(&member.app_id)
                    .then_some(member.app_id);
                if !observation.is_desktop_root(window_id) && prior_handoff_app.is_none() {
                    continue;
                }

                let rank = (
                    !member.snapshot.foreground,
                    member.snapshot.minimized,
                    window_id,
                );
                if fresh_candidate
                    .as_ref()
                    .is_none_or(|(fg, min, id, _)| rank < (*fg, *min, *id))
                {
                    fresh_candidate = Some((rank.0, rank.1, rank.2, prior_handoff_app));
                }
            }

            if let Some((_, _, window_id, prior_handoff_app)) = fresh_candidate {
                observation.stage_handoff_seed(&self.catalog, app_id, window_id)?;
                claimed_windows.insert(window_id);
                staged_apps.insert(app_id);
                staged.adopted.push(StagedLaunchHandoff {
                    app_id,
                    window_id,
                    prior_handoff_app,
                });
            } else if saw_fresh {
                staged.fresh_seen.push(app_id);
            }
        }

        if !staged_apps.is_empty() {
            observation.recompute_applications_closed(&self.catalog, &staged_apps);
        }
        Ok(staged)
    }

    pub(super) fn commit_staged_launch_handoffs(&mut self, staged: StagedLaunchHandoffs) {
        for app_id in staged.superseded {
            self.launch_handoffs.remove(&app_id);
        }
        for app_id in staged.fresh_seen {
            if let Some(handoff) = self.launch_handoffs.get_mut(&app_id) {
                handoff.saw_fresh_target_window = true;
            }
        }
        for adopted in staged.adopted {
            self.catalog.commit_staged_handoff_seed(
                adopted.app_id,
                adopted.window_id,
                adopted.prior_handoff_app,
            );
            self.applications.detach_handoff(adopted.app_id);
            if let Some(done) = self.launch_handoffs.remove(&adopted.app_id) {
                self.handoff_adopted_apps.insert(adopted.app_id, done.info);
            }
        }
    }

    fn member_in_managed_job(
        &self,
        app_id: u64,
        member: &crate::family::Member,
        target: &HandoffTarget,
        matches_console: bool,
    ) -> bool {
        if self.applications.is_in_job(app_id, member.snapshot.pid) {
            return true;
        }
        if matches_console || matches!(target, HandoffTarget::PackageFamily(_)) {
            let hosted =
                crate::app_identity::hosted_uwp_pid(member.target.hwnd(), member.snapshot.pid);
            if hosted != member.snapshot.pid && self.applications.is_in_job(app_id, hosted) {
                return true;
            }
        }
        false
    }

    fn catalog_managed_contains_member(
        &self,
        app_id: u64,
        member: &crate::family::Member,
        target: &HandoffTarget,
        matches_console: bool,
    ) -> bool {
        if self
            .catalog
            .managed_contains_pid(app_id, member.snapshot.pid)
        {
            return true;
        }
        if matches_console || matches!(target, HandoffTarget::PackageFamily(_)) {
            let hosted =
                crate::app_identity::hosted_uwp_pid(member.target.hwnd(), member.snapshot.pid);
            if hosted != member.snapshot.pid && self.catalog.managed_contains_pid(app_id, hosted) {
                return true;
            }
        }
        false
    }

    pub(super) fn advance_launch_handoffs(&mut self) {
        if self.launch_handoffs.is_empty() {
            return;
        }
        if !self.desktop_authorized || !self.authority.allowed() {
            let pending: Vec<u64> = self
                .launch_handoffs
                .iter()
                .filter_map(|(&id, h)| h.exited_at.is_some().then_some(id))
                .collect();
            for app_id in pending {
                let exit_code = self
                    .launch_handoffs
                    .remove(&app_id)
                    .and_then(|h| h.exit_code)
                    .or(Some(0));
                self.catalog.retire_managed(app_id);
                self.observed = 0;
                self.broadcast(ServerEvent::AppExited { app_id, exit_code });
            }
            return;
        }
        if !self.ordinary_desktop_ready() {
            return;
        }

        // Drop handoff trackers once the launched job directly opens its own window.
        self.launch_handoffs.retain(|&app_id, _| {
            !self
                .catalog
                .members
                .values()
                .any(|m| m.app_id == app_id && is_handoff_candidate_root(m))
        });

        let now = Instant::now();
        for (&app_id, handoff) in &mut self.launch_handoffs {
            if handoff.exited_at.is_none()
                && let Some(code) = self.applications.root_exit_code(app_id)
                && allows_handoff_on_exit(&handoff.target, Some(code))
            {
                handoff.exited_at = Some(now);
                handoff.exit_code = Some(code);
                handoff.deadline = Some(now + HANDOFF_WINDOW_DEADLINE);
            }
        }

        let mut active_console: Vec<u64> = self
            .launch_handoffs
            .iter()
            .filter_map(|(&id, h)| {
                (h.exited_at.is_none() && h.console_handoff_deadline.is_some()).then_some(id)
            })
            .collect();
        active_console.sort_unstable();

        let mut changed = false;
        for app_id in active_console {
            let expired = self
                .launch_handoffs
                .get(&app_id)
                .and_then(|h| h.console_handoff_deadline)
                .is_some_and(|deadline| now >= deadline);
            if expired {
                if let Some(h) = self.launch_handoffs.get_mut(&app_id) {
                    h.console_handoff_deadline = None;
                }
                continue;
            }
            let target = self.launch_handoffs.get(&app_id).and_then(|handoff| {
                self.find_default_terminal_window(app_id, &handoff.prior_windows)
            });
            if let Some(target) = target
                && self
                    .catalog
                    .bind_handoff_seed(app_id, &target, None)
                    .is_ok()
            {
                self.applications.detach_handoff(app_id);
                if let Some(done) = self.launch_handoffs.remove(&app_id) {
                    self.handoff_adopted_apps.insert(app_id, done.info);
                }
                changed = true;
            }
        }

        let mut active_exited: Vec<u64> = self
            .launch_handoffs
            .iter()
            .filter_map(|(&id, h)| h.exited_at.is_some().then_some(id))
            .collect();
        active_exited.sort_unstable();

        for app_id in active_exited {
            let Some((allow_existing_fallback, saw_fresh_already)) =
                self.launch_handoffs.get(&app_id).map(|handoff| {
                    (
                        handoff.exited_at.is_some_and(|exited| {
                            now.saturating_duration_since(exited) >= HANDOFF_EXISTING_FALLBACK
                        }),
                        handoff.saw_fresh_target_window,
                    )
                })
            else {
                continue;
            };

            let (matched, saw_fresh_now) = {
                let Some(handoff) = self.launch_handoffs.get(&app_id) else {
                    continue;
                };
                self.find_handoff_window(
                    app_id,
                    &handoff.target,
                    &handoff.prior_windows,
                    allow_existing_fallback && !saw_fresh_already,
                )
            };
            if saw_fresh_now && let Some(handoff) = self.launch_handoffs.get_mut(&app_id) {
                handoff.saw_fresh_target_window = true;
            }

            if let Some((target, prior_handoff_app)) = matched
                && self
                    .catalog
                    .bind_handoff_seed(app_id, &target, prior_handoff_app)
                    .is_ok()
            {
                self.applications.detach_handoff(app_id);
                if let Some(done) = self.launch_handoffs.remove(&app_id) {
                    self.handoff_adopted_apps.insert(app_id, done.info);
                }
                changed = true;
                continue;
            }

            if self
                .launch_handoffs
                .get(&app_id)
                .is_some_and(|handoff| handoff.deadline.is_some_and(|deadline| now >= deadline))
            {
                let exit_code = self
                    .launch_handoffs
                    .remove(&app_id)
                    .and_then(|h| h.exit_code)
                    .or(Some(0));
                if !self.applications.contains(app_id) {
                    self.catalog.retire_managed(app_id);
                    changed = true;
                    self.broadcast(ServerEvent::AppExited { app_id, exit_code });
                }
            }
        }

        if changed {
            self.observed = 0;
            self.observe();
        }
    }

    fn is_window_mapped(&self, window_id: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.identity.target.window_id() == Some(window_id))
            || self
                .parallel
                .parked
                .values()
                .any(|v| v.identity.target.window_id() == Some(window_id))
    }

    fn find_handoff_window(
        &self,
        app_id: u64,
        expected: &HandoffTarget,
        prior_windows: &HashSet<u64>,
        allow_existing_fallback: bool,
    ) -> (Option<(TrackedWindow, Option<u64>)>, bool) {
        let mut fallback: Option<(bool, bool, u64, TrackedWindow, Option<u64>)> = None;
        let mut fresh_candidate: Option<(bool, bool, u64, TrackedWindow, Option<u64>)> = None;
        let mut saw_fresh_matching = false;
        let mut mapped_target_is_foreground = false;

        for (&window_id, member) in &self.catalog.members {
            if !is_handoff_candidate_root(member)
                || !(member.snapshot.visible || member.snapshot.minimized)
                || member.app_id == app_id
            {
                continue;
            }
            if !window_matches_handoff_target(member, expected) {
                continue;
            }

            let is_fresh = !prior_windows.contains(&window_id);
            if is_fresh {
                saw_fresh_matching = true;
            }
            if self.is_window_mapped(window_id) {
                if member.snapshot.foreground {
                    mapped_target_is_foreground = true;
                }
                continue;
            }

            let prior_handoff_app = self
                .handoff_adopted_apps
                .contains_key(&member.app_id)
                .then_some(member.app_id);

            if is_fresh {
                if !self.catalog.is_desktop_member(window_id) && prior_handoff_app.is_none() {
                    continue;
                }
                let rank = (
                    !member.snapshot.foreground,
                    member.snapshot.minimized,
                    window_id,
                );
                if fresh_candidate
                    .as_ref()
                    .is_none_or(|(fg, min, id, _, _)| rank < (*fg, *min, *id))
                {
                    fresh_candidate = Some((
                        rank.0,
                        rank.1,
                        rank.2,
                        member.target.clone(),
                        prior_handoff_app,
                    ));
                }
            } else if allow_existing_fallback
                && (self.catalog.is_desktop_member(window_id) || prior_handoff_app.is_some())
            {
                let rank = (
                    !member.snapshot.foreground,
                    member.snapshot.minimized,
                    window_id,
                );
                if fallback
                    .as_ref()
                    .is_none_or(|(fg, min, id, _, _)| rank < (*fg, *min, *id))
                {
                    fallback = Some((
                        rank.0,
                        rank.1,
                        rank.2,
                        member.target.clone(),
                        prior_handoff_app,
                    ));
                }
            }
        }

        let matched = fresh_candidate
            .map(|(_, _, _, target, prior)| (target, prior))
            .or_else(|| {
                (!saw_fresh_matching && !mapped_target_is_foreground)
                    .then_some(fallback)
                    .flatten()
                    .map(|(_, _, _, target, prior)| (target, prior))
            });
        (matched, saw_fresh_matching)
    }

    fn find_default_terminal_window(
        &self,
        app_id: u64,
        prior_windows: &HashSet<u64>,
    ) -> Option<TrackedWindow> {
        let mut fresh_candidate: Option<(bool, bool, u64, TrackedWindow)> = None;
        for (&window_id, member) in &self.catalog.members {
            if !is_handoff_candidate_root(member)
                || !(member.snapshot.visible || member.snapshot.minimized)
                || member.app_id == app_id
                || prior_windows.contains(&window_id)
                || self.is_window_mapped(window_id)
                || !self.catalog.is_desktop_member(window_id)
                || !window_matches_default_terminal_host(member)
            {
                continue;
            }
            let rank = (
                !member.snapshot.foreground,
                member.snapshot.minimized,
                window_id,
            );
            if fresh_candidate
                .as_ref()
                .is_none_or(|(fg, min, id, _)| rank < (*fg, *min, *id))
            {
                fresh_candidate = Some((rank.0, rank.1, rank.2, member.target.clone()));
            }
        }
        fresh_candidate.map(|(_, _, _, target)| target)
    }

    #[cfg(test)]
    pub(super) fn insert_test_launch_handoff(
        &mut self,
        app_id: u64,
        exe: PathBuf,
        prior_windows: HashSet<u64>,
        exited_at: Option<Instant>,
    ) {
        self.launch_handoffs.insert(
            app_id,
            LaunchHandoff {
                info: anyremote_session::AppInfo {
                    app_id,
                    launcher_id: None,
                    label: "TestHandoff".into(),
                    process_id: None,
                    state: anyremote_session::AppState::Running,
                },
                target: HandoffTarget::Executable(canonical_exe(&exe).unwrap_or(exe)),
                prior_windows,
                saw_fresh_target_window: false,
                exited_at,
                exit_code: exited_at.map(|_| 1),
                deadline: exited_at.map(|t| t + HANDOFF_WINDOW_DEADLINE),
                console_handoff_deadline: None,
            },
        );
    }

    #[cfg(test)]
    pub(super) fn find_handoff_window_for_test(
        &self,
        app_id: u64,
        exe: &Path,
        prior_windows: &HashSet<u64>,
        allow_existing_fallback: bool,
    ) -> (Option<u64>, bool) {
        let target = HandoffTarget::Executable(canonical_exe(exe).unwrap_or_else(|| exe.into()));
        let (matched, saw_fresh) =
            self.find_handoff_window(app_id, &target, prior_windows, allow_existing_fallback);
        (matched.map(|(w, _)| w.id().value()), saw_fresh)
    }
}

fn is_handoff_candidate_root(member: &crate::family::Member) -> bool {
    member.role == WindowRole::Independent && !member.floating_overlay && !member.transient_popup
}

fn is_console_handoff_target(target: &HandoffTarget) -> bool {
    matches!(target, HandoffTarget::Executable(exe) if is_console_subsystem_executable(exe))
}

fn is_console_subsystem_executable(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    let buf = &buf[..n];
    if buf.len() < 0x40 || &buf[0..2] != b"MZ" {
        return false;
    }
    let pe_off = u32::from_le_bytes([buf[0x3c], buf[0x3d], buf[0x3e], buf[0x3f]]) as usize;
    let opt_off = match pe_off.checked_add(24) {
        Some(off) if off + 70 <= buf.len() && &buf[pe_off..pe_off + 4] == b"PE\0\0" => off,
        _ => return false,
    };
    let magic = u16::from_le_bytes([buf[opt_off], buf[opt_off + 1]]);
    if magic != 0x10B && magic != 0x20B {
        return false;
    }
    let subsystem = u16::from_le_bytes([buf[opt_off + 68], buf[opt_off + 69]]);
    subsystem == 3 // IMAGE_SUBSYSTEM_WINDOWS_CUI
}

fn window_matches_default_terminal_host(member: &crate::family::Member) -> bool {
    let effective_pid =
        crate::app_identity::hosted_uwp_pid(member.target.hwnd(), member.snapshot.pid);
    if process_matches_package_family(effective_pid, "Microsoft.WindowsTerminal_8wekyb3d8bbwe") {
        return true;
    }
    let Ok(lease) = native::ProcessLease::open(effective_pid) else {
        return false;
    };
    lease.alive()
        && crate::app_identity::process_image_path(lease.handle())
            .and_then(|p| p.file_name().map(|f| f.to_os_string()))
            .and_then(|f| f.into_string().ok())
            .is_some_and(|name| name.eq_ignore_ascii_case("WindowsTerminal.exe"))
}

fn allows_handoff_on_exit(target: &HandoffTarget, exit_code: Option<u32>) -> bool {
    match target {
        HandoffTarget::Executable(exe) => {
            allows_single_instance_handoff_exit(exe, exit_code)
                && has_live_gui_process_for_image(exe)
        }
        // Packaged MSIX entry points such as Windows Terminal (`wt.exe`) activate
        // their real GUI server (`WindowsTerminal.exe`) out-of-process via
        // Packaged COM and exit 0 before the new server finishes creating its HWND.
        HandoffTarget::PackageFamily(_) => exit_code == Some(0),
    }
}

fn window_matches_handoff_target(member: &crate::family::Member, expected: &HandoffTarget) -> bool {
    match expected {
        HandoffTarget::Executable(exe) => process_matches_executable(member.snapshot.pid, exe),
        HandoffTarget::PackageFamily(family) => {
            let effective_pid =
                crate::app_identity::hosted_uwp_pid(member.target.hwnd(), member.snapshot.pid);
            process_matches_package_family(effective_pid, family)
        }
    }
}

fn process_matches_package_family(pid: u32, expected_family: &str) -> bool {
    let Ok(lease) = native::ProcessLease::open(pid) else {
        return false;
    };
    if !lease.alive() {
        return false;
    }
    let Some(aumid) = crate::app_identity::process_aumid(lease.handle()) else {
        return false;
    };
    aumid
        .split_once('!')
        .is_some_and(|(family, _)| family.eq_ignore_ascii_case(expected_family))
}

fn allows_single_instance_handoff_exit(executable: &Path, exit_code: Option<u32>) -> bool {
    match exit_code {
        Some(0) => true,
        // Spawning `%SystemRoot%\explorer.exe` while the interactive Windows
        // Shell is already running delegates a new `CabinetWClass` window via
        // COM/DDE to the live shell process and exits with status 1.
        Some(1) => executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe")),
        _ => false,
    }
}

fn canonical_exe(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .and_then(|resolved| {
            resolved
                .to_str()
                .and_then(|s| s.strip_prefix(r"\\?\"))
                .map(PathBuf::from)
        })
        .or_else(|| Some(path.to_path_buf()))
}

fn strip_verbatim_prefix(path: &Path) -> &Path {
    path.to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .map(Path::new)
        .unwrap_or(path)
}

fn normalized_components(path: &Path) -> Option<(String, Vec<String>)> {
    use std::path::Component;

    let path = strip_verbatim_prefix(path);
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    let mut parts = Vec::new();

    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                prefix = Some(p.as_os_str().to_string_lossy().to_ascii_lowercase());
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().to_ascii_lowercase());
            }
            Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }

    if !has_root {
        return None;
    }
    Some((prefix.unwrap_or_default(), parts))
}

fn is_generic_container_dir(parts: &[String]) -> bool {
    let seg = |i: usize| parts.get(i).map(String::as_str);
    match parts.len() {
        0 => true,
        1 => matches!(
            seg(0),
            Some(
                "windows"
                    | "program files"
                    | "program files (x86)"
                    | "programdata"
                    | "users"
                    | "temp"
                    | "tmp"
            )
        ),
        2 => {
            matches!(
                (seg(0), seg(1)),
                (Some("windows"), Some("system32" | "syswow64"))
                    | (
                        Some("program files" | "program files (x86)"),
                        Some("common files" | "windowsapps")
                    )
                    | (Some("users"), Some(_))
            )
        }
        3 => {
            seg(0) == Some("users")
                && matches!(
                    seg(2),
                    Some("desktop" | "downloads" | "documents" | "appdata")
                )
        }
        4 => {
            seg(0) == Some("users")
                && seg(2) == Some("appdata")
                && matches!(seg(3), Some("local" | "roaming" | "locallow"))
        }
        5 => {
            seg(0) == Some("users")
                && seg(2) == Some("appdata")
                && seg(3) == Some("local")
                && matches!(seg(4), Some("programs" | "temp"))
        }
        _ => false,
    }
}

fn is_versioned_app_dir(name: &str) -> bool {
    if name == "current" {
        return true;
    }
    if let Some(rest) = name
        .strip_prefix("app-")
        .or_else(|| name.strip_prefix("app_"))
    {
        return rest.bytes().next().is_some_and(|b| b.is_ascii_digit());
    }
    if let Some(rest) = name.strip_prefix('v') {
        return rest.bytes().next().is_some_and(|b| b.is_ascii_digit());
    }
    name.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

fn executable_matches_handoff_target(actual: &Path, expected: &Path) -> bool {
    let Some((actual_prefix, actual_parts)) = normalized_components(actual) else {
        return false;
    };
    let Some((expected_prefix, expected_parts)) = normalized_components(expected) else {
        return false;
    };
    if actual_prefix != expected_prefix {
        return false;
    }
    if actual_parts == expected_parts {
        return true;
    }

    let (Some(actual_name), Some(expected_name)) = (actual_parts.last(), expected_parts.last())
    else {
        return false;
    };
    let actual_dir = &actual_parts[..actual_parts.len() - 1];
    let expected_dir = &expected_parts[..expected_parts.len() - 1];

    if actual_name == expected_name {
        // Stub launcher at `<install_root>\<App>.exe` handing off to a
        // versioned/nested GUI binary such as `<install_root>\app-1.0.9272\<App>.exe`
        // (Discord, Squirrel/Velopack, Electron) or `<install_root>\current\<App>.exe`.
        if actual_dir.len() > expected_dir.len()
            && actual_dir.len() - expected_dir.len() <= 2
            && actual_dir.starts_with(expected_dir)
            && !is_generic_container_dir(expected_dir)
        {
            return true;
        }

        // Shortcut pinned to one versioned subdirectory (e.g. `app-1.0.9272`)
        // handing off to an already-running sibling version (`app-1.0.9273`).
        if actual_dir.len() == expected_dir.len()
            && actual_dir.len() >= 2
            && actual_dir[..actual_dir.len() - 1] == expected_dir[..expected_dir.len() - 1]
            && !is_generic_container_dir(&expected_dir[..expected_dir.len() - 1])
            && is_versioned_app_dir(&actual_dir[actual_dir.len() - 1])
            && is_versioned_app_dir(&expected_dir[expected_dir.len() - 1])
        {
            return true;
        }
    }

    // Same-directory launcher wrapper such as `blender-launcher.exe` -> `blender.exe`.
    if actual_dir == expected_dir && !is_generic_container_dir(expected_dir) {
        let actual_stem = actual_name.strip_suffix(".exe").unwrap_or(actual_name);
        let expected_stem = expected_name.strip_suffix(".exe").unwrap_or(expected_name);
        if let Some(base) = expected_stem
            .strip_suffix("-launcher")
            .or_else(|| expected_stem.strip_suffix("_launcher"))
            && !base.is_empty()
            && actual_stem == base
        {
            return true;
        }
    }

    false
}

fn process_matches_executable(pid: u32, expected: &Path) -> bool {
    let Ok(lease) = native::ProcessLease::open(pid) else {
        return false;
    };
    if !lease.alive() {
        return false;
    }
    let Some(actual) = crate::app_identity::process_image_path(lease.handle()) else {
        return false;
    };
    let Some(actual_canon) = canonical_exe(&actual) else {
        return false;
    };
    executable_matches_handoff_target(&actual_canon, expected)
}

fn has_live_gui_process_for_image(expected: &Path) -> bool {
    use windows::core::BOOL;

    unsafe extern "system" fn collect_pids(
        hwnd: HWND,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> BOOL {
        let mut pid = 0u32;
        // SAFETY: reads only the owning PID of each enumerated top-level HWND.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != 0 {
            // SAFETY: lparam borrows the caller's stack-owned HashSet<u32> during synchronous EnumWindows.
            let pids = unsafe { &mut *(lparam.0 as *mut HashSet<u32>) };
            pids.insert(pid);
        }
        BOOL(1)
    }

    let mut pids = HashSet::new();
    // SAFETY: synchronous top-level window walk on this desktop with valid pointer to `pids`.
    let _ = unsafe {
        EnumWindows(
            Some(collect_pids),
            windows::Win32::Foundation::LPARAM((&mut pids as *mut HashSet<u32>) as isize),
        )
    };

    pids.into_iter()
        .any(|pid| process_matches_executable(pid, expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_handoff_exit_policy_accepts_explorer_exit_one_and_rejects_other_failures() {
        assert!(allows_single_instance_handoff_exit(
            Path::new(r"C:\Program Files\Microsoft VS Code\Code.exe"),
            Some(0)
        ));
        assert!(!allows_single_instance_handoff_exit(
            Path::new(r"C:\Program Files\Microsoft VS Code\Code.exe"),
            Some(1)
        ));
        assert!(allows_single_instance_handoff_exit(
            Path::new(r"C:\Windows\explorer.exe"),
            Some(1)
        ));
        assert!(allows_single_instance_handoff_exit(
            Path::new(r"C:\WINDOWS\Explorer.EXE"),
            Some(0)
        ));
        assert!(!allows_single_instance_handoff_exit(
            Path::new(r"C:\Windows\explorer.exe"),
            Some(2)
        ));
        assert!(!allows_single_instance_handoff_exit(
            Path::new(r"C:\Windows\explorer.exe"),
            None
        ));
        assert!(allows_handoff_on_exit(
            &HandoffTarget::PackageFamily("Microsoft.WindowsTerminal_8wekyb3d8bbwe".into()),
            Some(0)
        ));
        assert!(!allows_handoff_on_exit(
            &HandoffTarget::PackageFamily("Microsoft.WindowsTerminal_8wekyb3d8bbwe".into()),
            Some(1)
        ));
    }

    #[test]
    fn pe_subsystem_detection_distinguishes_console_from_gui_executables() {
        assert!(is_console_subsystem_executable(Path::new(
            r"C:\Windows\System32\cmd.exe"
        )));
        assert!(!is_console_subsystem_executable(Path::new(
            r"C:\Windows\System32\regedit.exe"
        )));
    }

    #[test]
    fn handoff_executable_matching_supports_versioned_subdirs_and_launcher_stubs_safely() {
        // Exact match (case-insensitive and verbatim prefix).
        assert!(executable_matches_handoff_target(
            Path::new(r"\\?\c:\program files\microsoft vs code\code.exe"),
            Path::new(r"C:\Program Files\Microsoft VS Code\Code.exe")
        ));

        // Squirrel / Velopack / Electron root stub -> versioned app subdirectory (Discord, balenaEtcher, etc.).
        assert!(executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\Discord\app-1.0.9272\Discord.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\Discord\Discord.exe")
        ));
        assert!(executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\balena_etcher\app-2.1.2\balenaEtcher.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\balena_etcher\balenaEtcher.exe")
        ));
        assert!(executable_matches_handoff_target(
            Path::new(r"D:\Discord\app-1.0.9273\bin\Discord.exe"),
            Path::new(r"D:\Discord\Discord.exe")
        ));

        // Sibling versioned release directories under the same app install root.
        assert!(executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\Discord\app-1.0.9272\Discord.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\Discord\app-1.0.9273\Discord.exe")
        ));
        assert!(executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\MyApp\current\MyApp.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\MyApp\app-2.0.0\MyApp.exe")
        ));

        // Same-directory `-launcher` / `_launcher` wrapper stub (e.g. Blender).
        assert!(executable_matches_handoff_target(
            Path::new(r"C:\Program Files\Blender Foundation\Blender 4.5\blender.exe"),
            Path::new(r"C:\Program Files\Blender Foundation\Blender 4.5\blender-launcher.exe")
        ));

        // Reject different executables, deeper nesting, non-versioned siblings, and generic container dirs.
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\Discord\app-1.0.9272\Update.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\Discord\Discord.exe")
        ));
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\Discord\a\b\c\Discord.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\Discord\Discord.exe")
        ));
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Apps\Foo\app.exe"),
            Path::new(r"C:\Apps\Bar\app.exe")
        ));
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Windows\System32\foo.exe"),
            Path::new(r"C:\Windows\foo.exe")
        ));
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Users\alice\AppData\Local\Programs\Other\foo.exe"),
            Path::new(r"C:\Users\alice\AppData\Local\Programs\foo.exe")
        ));
        assert!(!executable_matches_handoff_target(
            Path::new(r"C:\Program Files\Other\foo.exe"),
            Path::new(r"C:\Program Files\foo.exe")
        ));
    }
}
