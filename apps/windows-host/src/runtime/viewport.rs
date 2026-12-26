//! A viewport owns the source placement until detach. Keep cleanup, the OS's
//! asynchronous display change, and the first new capture on the native actor.
use super::{
    viewport_placement::{PlacementLease, ResizePreparation, RestoreStatus},
    *,
};
use crate::remote_display::{
    ConsoleTwinDisplays, Controller, DisplayPool, EpochEnded, PhysicalReturnPlan, WorkspaceTwins,
    apply_physical_return_async, console_twin_available, plan_physical_return,
};
use anyremote_session::{WindowViewportMode, media::ViewMapping};
mod layout;
mod modes;
mod parked;
mod reachability;
pub(super) use reachability::unreachable_press;
mod routing;
#[cfg(test)]
mod test_observation;

pub(super) const CHANGE_TIMEOUT: Duration = Duration::from_secs(8);
const CONSOLE_IDLE_DEPART_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub(in crate::runtime) struct ViewportBusy(pub(super) &'static str);

impl std::fmt::Display for ViewportBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ViewportBusy {}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Admission,
    Cleanup,
    // None preserves the source monitor. Some is the exact native DPI whose
    // observation is required, including when it differs from the client DPI.
    Display {
        target_dpi: Option<u32>,
        preserve_natural: bool,
    },
    /// Moves a window onto a target twin monitor (either migrating from a
    /// physical monitor in coexisting console mode, or hopping across
    /// different-DPI twin monitors) before final sizing.
    TwinHop {
        target_dpi: u32,
        target_bounds: [i32; 4],
        preserve_natural: bool,
    },
    Resizing(Option<u32>, u32),
    Settle {
        target_dpi: Option<u32>,
        monitor_dpi: u32,
        owned_resize: bool,
    },
    Frame {
        target_dpi: Option<u32>,
        floor: u64,
        monitor_dpi: u32,
    },
}

#[derive(Clone, Copy)]
struct Request {
    connection: u64,
    /// A rejected press has already received an input result. Its private
    /// placement transaction publishes only the normal mapping and video.
    id: Option<RequestId>,
    attachment: u64,
    size: [u32; 2],
    /// A DPI transition may make the richer frame hint temporarily unknown.
    initial_fixed: Option<bool>,
    /// None is the existing Resize command, whose extent is in source pixels.
    dpi: Option<u32>,
    deadline: Instant,
    observed_dpi: Option<u32>,
    cleanup_wait: Option<&'static str>,
    hopped: bool,
    topology_extended: bool,
    scale_changed: bool,
    stage: Stage,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ConsoleOrigin {
    /// Window lived on a physical workstation monitor prior to mapping.
    Physical {
        device: [u16; 32],
        window: anyremote_windows_control::Rect,
        maximized: bool,
    },
    /// Window was created while on a coexisting console twin virtual monitor.
    BornOnTwin,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ConsoleReturnState {
    Idle,
    Submitted { deadline: Instant },
}

struct Source {
    target: TrackedWindow,
    display: Option<Controller>,
    route: routing::Routing,
    placement: PlacementLease,
    resize: viewport_resize::Worker,
    modes: modes::Modes,
    retiring: bool,
    layout_write: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    frozen: bool,
    console_origin: Option<ConsoleOrigin>,
    console_return: ConsoleReturnState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeStart {
    Submitted,
    Unchanged,
    PreservedExternal,
}

#[derive(Default)]
pub(super) struct Viewports {
    layout: Option<layout::Transaction>,
    pending_layout: Option<layout::PendingLayout>,
    layout_receipt: Option<layout::Receipt>,
    layout_generations: HashMap<u64, u64>,
    request: Option<Request>,
    pub(super) mode_request: Option<super::window_mode::Request>,
    source: Option<Source>,
    parked: parked::Placements,
    displays: DisplayPool,
    twins: Option<WorkspaceTwins>,
    /// Original client-space workspace from the latest `SetWindowViewport`.
    requested_workspace: Option<anyremote_session::ViewerWorkspace>,
    /// Host-space workspace translated by `twins.offset()` (identical to
    /// `requested_workspace` in exclusive RDS mode).
    active_workspace: Option<anyremote_session::ViewerWorkspace>,
    retry: Option<(Instant, u64)>,
    console_idle_deadline: Option<Instant>,
}

impl Viewports {
    pub(super) fn take_display_change(&self) -> bool {
        self.displays.take_changed()
    }

    #[cfg(test)]
    pub(super) fn frame_waiting(&self) -> bool {
        self.request
            .is_some_and(|r| matches!(r.stage, Stage::Frame { .. }))
    }

    #[cfg(test)]
    pub(super) fn await_test_frame(&mut self, connection: u64, attachment: u64) {
        self.request = Some(Request {
            connection,
            id: None,
            attachment,
            size: [640, 480],
            initial_fixed: Some(false),
            dpi: None,
            deadline: Instant::now() + CHANGE_TIMEOUT,
            observed_dpi: None,
            cleanup_wait: None,
            hopped: false,
            topology_extended: false,
            scale_changed: false,
            stage: Stage::Frame {
                target_dpi: None,
                floor: 1,
                monitor_dpi: 96,
            },
        });
    }

    pub(super) fn busy(&self) -> bool {
        self.layout.is_some()
            || self.request.is_some()
            || self.mode_request.is_some()
            || self.restoring()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let request = self.request.map(|r| {
            self.retry
                .map_or(r.deadline, |(next, _)| next.min(r.deadline))
        });
        request
            .into_iter()
            .chain(self.mode_request.map(window_mode::Request::wake_at))
            .chain(
                self.source
                    .as_ref()
                    .filter(|s| s.retiring)
                    .and_then(Source::restore_deadline),
            )
            .chain(self.parked.deadline())
            .chain(self.parked.restore_deadline())
            .chain(self.layout.as_ref().and_then(|layout| layout.deadline))
            .chain(self.pending_layout.as_ref().map(|pending| pending.deadline))
            .chain(self.console_idle_deadline)
            .min()
    }

    pub(super) fn restore_deadline_due(&self, now: Instant) -> bool {
        self.source
            .as_ref()
            .filter(|s| s.retiring)
            .and_then(Source::restore_deadline)
            .is_some_and(|deadline| now >= deadline)
    }

    pub(super) fn restoring(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.retiring)
    }

    pub(super) fn resize_completed(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.resize.completed() || source.modes.worker.completed())
    }

    pub(super) fn manages_placement(&self) -> bool {
        self.source.is_some()
    }
}

pub(super) fn pending_restore() -> CleanupResult {
    CleanupResult::Pending {
        error: Runtime::failure(ErrorCode::CleanupPending, "restoring the source viewport"),
    }
}

fn physical_extent(size: [u32; 2], monitor: u32, client: u32) -> [u32; 2] {
    size.map(|axis| {
        let scaled =
            (u64::from(axis) * u64::from(monitor) + u64::from(client / 2)) / u64::from(client);
        scaled.clamp(64, 8192) as u32
    })
}

fn viewport_resize_size(
    snapshot: &WindowSnapshot,
    frame: Option<anyremote_session::WindowFrame>,
    requested: [u32; 2],
    initial_fixed: bool,
) -> Option<[u32; 2]> {
    // Native maximized placement and an explicitly fixed frame own their size.
    // DPI routing still precedes this decision; the new capture reports the
    // resulting natural client extent, even when it exceeds the client viewport.
    if snapshot.maximized || frame.map_or(initial_fixed, |frame| !frame.can_resize) {
        return None;
    }
    // A same-size normal window can still need a minimal fit translation.
    // Only the native plan can prove that the whole operation is a no-op.
    Some(requested)
}

fn twin_monitor_for_origin(
    workspace: &anyremote_session::ViewerWorkspace,
) -> Option<anyremote_session::WorkspaceMonitor> {
    let [x, y] = workspace.anchor_origin;
    if let Some(exact) = workspace
        .monitors
        .iter()
        .find(|m| x >= m.bounds[0] && x < m.bounds[2] && y >= m.bounds[1] && y < m.bounds[3])
    {
        return Some(*exact);
    }
    workspace
        .monitors
        .iter()
        .min_by_key(|m| {
            let cx = i64::from(x).clamp(i64::from(m.bounds[0]), i64::from(m.bounds[2]) - 1);
            let cy = i64::from(y).clamp(i64::from(m.bounds[1]), i64::from(m.bounds[3]) - 1);
            let dx = i64::from(x) - cx;
            let dy = i64::from(y) - cy;
            dx * dx + dy * dy
        })
        .copied()
}

/// Only called after the frame and source have both reached the selected DPI.
fn viewport_mode(target_dpi: Option<u32>, client_dpi: u32) -> WindowViewportMode {
    match target_dpi {
        None => WindowViewportMode::Preserved,
        Some(dpi) if dpi == client_dpi => WindowViewportMode::Adapted,
        Some(_) => WindowViewportMode::Adjusted,
    }
}

/// PM-aware roots must themselves observe the new display DPI. Legacy windows
/// can continue rendering at their application DPI on the newly scaled desktop.
fn window_layout_ready(
    target: &TrackedWindow,
    snapshot: &WindowSnapshot,
    dpi: u32,
) -> Result<bool> {
    use windows::Win32::UI::HiDpi::*;
    target.validate()?;
    // SAFETY: observe only the retained root's awareness context.
    let awareness =
        unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(target.hwnd())) };
    target.validate()?;
    ensure!(
        awareness != DPI_AWARENESS_INVALID,
        "unknown window DPI awareness"
    );
    Ok(awareness != DPI_AWARENESS_PER_MONITOR_AWARE || snapshot.dpi == dpi)
}

impl Runtime {
    pub(super) fn begin_viewport(
        &mut self,
        connection: u64,
        id: RequestId,
        attachment: u64,
        size: [u32; 2],
        dpi: Option<u32>,
    ) -> Result<()> {
        self.begin_display_viewport(connection, id, attachment, size, dpi, None)
    }

    pub(super) fn begin_display_viewport(
        &mut self,
        connection: u64,
        id: RequestId,
        attachment: u64,
        size: [u32; 2],
        dpi: Option<u32>,
        workspace: Option<anyremote_session::ViewerWorkspace>,
    ) -> Result<()> {
        self.require_selected(connection, attachment)?;
        if self.viewport.busy() {
            return Err(ViewportBusy("another viewport operation is pending").into());
        }
        if let Some(superseded) = self.viewport.pending_layout.take() {
            self.control_event(
                superseded.connection,
                ServerEvent::Error {
                    request_id: superseded.request,
                    attachment: Some(superseded.anchor),
                    error: Self::failure(ErrorCode::Busy, "superseded by window viewport"),
                },
            );
        }
        let active = self.active.as_ref().context("attachment retired")?;
        let active_window_id = active.window_id()?;
        if self.catalog.is_transient_popup(active_window_id)
            || self.catalog.is_floating_overlay(active_window_id)
        {
            let target = &active.view.window()?.target;
            let snapshot = target.snapshot()?;
            ensure!(
                snapshot.visible && !snapshot.minimized,
                "source window is not visible"
            );
            let monitor_dpi = native::monitor_dpi(target).unwrap_or(snapshot.dpi.max(96));
            let extent = [
                snapshot.client.width().max(1),
                snapshot.client.height().max(1),
            ];
            let workspace_origin = if self.catalog.is_floating_overlay(active_window_id) {
                self.workspace_origin()
            } else {
                [0, 0]
            };
            let active_mut = self.active.as_mut().context("attachment retired")?;
            active_mut.view.refresh_frame();
            let min_mapping_id = active_mut.view.last_mapping_id().max(1);
            self.control_event(
                connection,
                ServerEvent::WindowViewport {
                    request_id: id,
                    attachment,
                    size: extent,
                    window_dpi: snapshot.dpi,
                    monitor_dpi,
                    mode: WindowViewportMode::Preserved,
                    min_mapping_id,
                    workspace_origin,
                },
            );
            return Ok(());
        }
        let target = &active.view.window()?.target;
        let initial_fixed = match target.snapshot() {
            Ok(snapshot) => {
                ensure!(
                    snapshot.visible && !snapshot.minimized,
                    "source window is not visible"
                );
                Some(
                    native::monitor_dpi(target)
                        .ok()
                        .and_then(|dpi| crate::window_frame::read(target, &snapshot, dpi))
                        .is_some_and(|frame| !frame.can_resize),
                )
            }
            // A concurrent WinEvent can invalidate the snapshot between layout
            // and viewport commands. Admit into Stage::Admission so bounded
            // observation retry settles it without rejecting the resize.
            Err(anyremote_windows_control::Error::StateChanged) => None,
            Err(error) => return Err(error.into()),
        };
        self.advance_input_scene("window viewport started");
        self.viewport.retry = None;
        self.viewport.requested_workspace = workspace;
        self.viewport.active_workspace = None;
        self.viewport.request = Some(Request {
            connection,
            id: Some(id),
            attachment,
            size,
            initial_fixed,
            dpi,
            deadline: Instant::now() + CHANGE_TIMEOUT,
            observed_dpi: None,
            cleanup_wait: None,
            hopped: false,
            topology_extended: false,
            scale_changed: false,
            stage: Stage::Admission,
        });
        self.advance_viewport();
        Ok(())
    }

    pub(in crate::runtime) fn workspace_origin(&self) -> [i32; 2] {
        self.viewport
            .twins
            .as_ref()
            .map_or([0, 0], WorkspaceTwins::offset)
    }

    pub(in crate::runtime) fn console_origin_for(
        &self,
        target: &TrackedWindow,
    ) -> Result<Option<ConsoleOrigin>> {
        let Some(WorkspaceTwins::Console(console)) = self.viewport.twins.as_ref() else {
            return Ok(None);
        };
        let area = native::WorkArea::for_window(target)?;
        let snapshot = target.snapshot()?;
        if console.is_twin_device(&area.device) {
            Ok(Some(ConsoleOrigin::BornOnTwin))
        } else {
            Ok(Some(ConsoleOrigin::Physical {
                device: area.device,
                window: snapshot.window,
                maximized: snapshot.maximized,
            }))
        }
    }

    pub(in crate::runtime) fn has_workspace_displays(&self) -> bool {
        !self.viewport.displays.in_use()
            && (self.workspace_drag
                || self
                    .authority
                    .remote_display_grant()
                    .ok()
                    .flatten()
                    .is_some()
                || self
                    .viewport
                    .twins
                    .as_ref()
                    .is_some_and(WorkspaceTwins::is_console)
                || console_twin_available())
    }

    pub(in crate::runtime) fn open_workspace_displays(&mut self, connection: u64) -> bool {
        if !self.has_workspace_displays() {
            return false;
        }
        if self
            .viewport
            .twins
            .as_ref()
            .is_some_and(|twins| !self.clients.contains_key(&twins.connection()))
        {
            let _ = self.restore_workspace_displays();
        }
        if self.viewport.twins.as_ref().is_some_and(|twins| {
            twins.connection() != connection
                && self
                    .active
                    .as_ref()
                    .is_none_or(|a| a.identity.connection_id != twins.connection())
                && self
                    .parallel
                    .parked
                    .values()
                    .all(|p| p.identity.connection_id != twins.connection())
                && self.viewport.source.is_none()
                && self.viewport.parked.sources.is_empty()
        }) {
            // Reclaim idle twin display ownership when the previous connection
            // owns no active or parked views (for example, a client reconnecting
            // after an abrupt termination before its old QUIC connection times out).
            if let Some(twins) = &mut self.viewport.twins {
                twins.set_connection(connection);
            }
        }
        if self.viewport.twins.is_none() {
            let remote_grant = self.authority.remote_display_grant().ok().flatten();
            self.viewport.twins = match remote_grant {
                Some(grant)
                    if matches!(
                        grant.backend,
                        crate::windows_session::RemoteDisplayBackend::LoopbackRdp { .. }
                    ) =>
                {
                    crate::remote_display::RdpTwinDisplays::open(&self.authority, connection)
                        .ok()
                        .map(WorkspaceTwins::Rdp)
                }
                Some(_) => crate::remote_display::TwinDisplays::open(&self.authority, connection)
                    .ok()
                    .map(|t| WorkspaceTwins::Remote(Box::new(t))),
                None => ConsoleTwinDisplays::open(connection)
                    .ok()
                    .map(WorkspaceTwins::Console),
            };
        }
        self.viewport
            .twins
            .as_ref()
            .is_some_and(|twins| twins.connection() == connection)
    }

    pub(in crate::runtime) fn confirm_workspace_displays(
        &mut self,
        connection: u64,
        workspace: &anyremote_session::ViewerWorkspace,
    ) -> Result<(anyremote_session::ViewerWorkspace, bool)> {
        ensure!(
            self.has_workspace_displays() && self.ordinary_desktop_ready(),
            "display workspace unavailable"
        );
        workspace.validate()?;
        self.viewport.console_idle_deadline = None;
        let mut opened = false;
        if self.viewport.twins.is_none() {
            let remote_grant = self.authority.remote_display_grant().ok().flatten();
            self.viewport.twins = Some(match remote_grant {
                Some(grant)
                    if matches!(
                        grant.backend,
                        crate::windows_session::RemoteDisplayBackend::LoopbackRdp { .. }
                    ) =>
                {
                    WorkspaceTwins::Rdp(crate::remote_display::RdpTwinDisplays::open(
                        &self.authority,
                        connection,
                    )?)
                }
                Some(_) => WorkspaceTwins::Remote(Box::new(
                    crate::remote_display::TwinDisplays::open(&self.authority, connection)?,
                )),
                None => WorkspaceTwins::Console(ConsoleTwinDisplays::open(connection)?),
            });
            opened = true;
        }
        ensure!(
            self.viewport
                .twins
                .as_ref()
                .is_some_and(|twins| twins.connection() == connection),
            "another connection owns the twin displays"
        );
        let twins = self
            .viewport
            .twins
            .as_mut()
            .expect("opened display workspace");
        let mutated = twins.apply(&self.authority, &workspace.monitors)?;
        let offset = twins.offset();
        let changed = opened || mutated;
        if changed {
            self.advance_input_scene("twin display configuration applied");
        }
        Ok((workspace.translated(offset)?, changed))
    }

    fn console_twins_idle(&self) -> bool {
        self.active.is_none()
            && self.parallel.parked.is_empty()
            && self.viewport.source.is_none()
            && self.viewport.parked.sources.is_empty()
            && self.workspace_launch.is_none()
            && self.launch_handoffs.is_empty()
            && self.viewport.request.is_none()
    }

    pub(in crate::runtime) fn maybe_depart_idle_console_twins(&mut self) {
        if !self.console_twins_idle() {
            self.viewport.console_idle_deadline = None;
            return;
        }
        if let Some(WorkspaceTwins::Console(console)) = self.viewport.twins.as_ref()
            && console.active_monitor_count() > 0
            && self.viewport.console_idle_deadline.is_none()
        {
            // All mapped windows have already been returned to physical monitors.
            // Keep the virtual monitor(s) warm briefly so switching windows or
            // retrying a mapping doesn't bounce the display topology; disconnect
            // still departs immediately in `restore_workspace_displays`.
            self.viewport.console_idle_deadline = Some(Instant::now() + CONSOLE_IDLE_DEPART_GRACE);
        }
    }

    pub(in crate::runtime) fn tick_idle_console_twins(&mut self) {
        if !self.console_twins_idle() {
            self.viewport.console_idle_deadline = None;
            return;
        }
        let Some(deadline) = self.viewport.console_idle_deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        self.viewport.console_idle_deadline = None;
        if let Some(WorkspaceTwins::Console(console)) = self.viewport.twins.as_mut()
            && console.active_monitor_count() > 0
        {
            match console.depart_monitors() {
                Ok(()) => {
                    crate::diagnostic!("departed idle console twin virtual monitors");
                    self.advance_input_scene("idle console twin monitors departed");
                }
                Err(error) => {
                    crate::diagnostic!("failed to depart idle console twin monitors: {error:#}");
                }
            }
        }
    }

    pub(in crate::runtime) fn restore_workspace_displays(&mut self) -> Result<()> {
        let Some(twins) = &mut self.viewport.twins else {
            return Ok(());
        };
        if self.clients.contains_key(&twins.connection()) && self.authority.allowed() {
            return Ok(());
        }
        if self.viewport.source.is_some() || !self.viewport.parked.sources.is_empty() {
            return Ok(());
        }
        self.viewport.console_idle_deadline = None;
        match twins.restore(&self.authority) {
            Ok(()) => {}
            Err(error) if error.is::<EpochEnded>() => {}
            Err(error) => return Err(error),
        }
        self.advance_input_scene("twin display configuration restored");
        self.viewport.twins = None;
        Ok(())
    }

    fn set_cleanup_wait(&mut self, wait: &'static str) {
        if let Some(pending) = self.viewport.request.as_mut() {
            pending.cleanup_wait = Some(wait);
        }
    }

    pub(super) fn advance_viewport(&mut self) {
        let Some(request) = self.viewport.request else {
            return;
        };
        if self.viewport.retry.is_some_and(|(time, revision)| {
            Instant::now() < time
                && Instant::now() < request.deadline
                && revision == self.tracker.revision()
        }) {
            return;
        }
        self.viewport.retry = None;
        if let Err(error) = self.apply_viewport(request) {
            let current = self.viewport.request.unwrap_or(request);
            if transient_observation(&error) && Instant::now() < current.deadline {
                // WinEvents normally wake the actor. Cover a concurrent
                // snapshot invalidation whose notification was already consumed.
                self.viewport.retry = Some((
                    Instant::now() + Duration::from_millis(10),
                    self.tracker.revision(),
                ));
            } else {
                let stage = self.viewport.request.map(|r| r.stage);
                let failure = if transient_observation(&error) {
                    anyhow::anyhow!(
                        "viewport observation timed out at {:?} (requested DPI {:?}, last observed monitor DPI {:?}, waiting on {}): {error}",
                        current.stage,
                        current.dpi,
                        current.observed_dpi,
                        current.cleanup_wait.unwrap_or("window observation")
                    )
                } else {
                    error.context(format!("window viewport {stage:?}"))
                };
                self.fail_viewport(request, failure);
            }
        }
    }

    fn apply_viewport(&mut self, request: Request) -> Result<()> {
        ensure!(
            Instant::now() < request.deadline,
            "viewport observation timed out at {:?} (requested DPI {:?}, last observed monitor DPI {:?}, waiting on {})",
            request.stage,
            request.dpi,
            request.observed_dpi,
            request.cleanup_wait.unwrap_or("window observation")
        );
        ensure!(
            self.authority.allowed(),
            "Windows session authority retired"
        );
        self.state
            .attachment(request.connection, request.attachment)?;
        match request.stage {
            Stage::Admission => {
                // Discovery can be invalidated by another window's layout
                // change. Wait within this request's existing deadline before
                // releasing input or changing either window's placement.
                self.set_cleanup_wait("catalog observation");
                self.require_observed()?;
                self.require_selected(request.connection, request.attachment)?;
                let initial_fixed = if let Some(fixed) = request.initial_fixed {
                    fixed
                } else {
                    let active = self.active.as_ref().context("attachment retired")?;
                    let target = &active.view.window()?.target;
                    let snapshot = target.snapshot()?;
                    ensure!(
                        snapshot.visible && !snapshot.minimized,
                        "source window is not visible"
                    );
                    native::monitor_dpi(target)
                        .ok()
                        .and_then(|dpi| crate::window_frame::read(target, &snapshot, dpi))
                        .is_some_and(|frame| !frame.can_resize)
                };
                ensure!(
                    self.authority.check_placement_cleanup()?,
                    "the original Windows placement grant is unavailable"
                );
                self.release_view();
                let current = self
                    .viewport
                    .request
                    .as_mut()
                    .context("viewport retired during admission")?;
                current.initial_fixed = Some(initial_fixed);
                current.stage = Stage::Cleanup;
                let request = *current;
                self.configure_viewport_display(request)
            }
            Stage::Cleanup => self.configure_viewport_display(request),
            Stage::Display {
                target_dpi,
                preserve_natural,
            } => self.size_viewport(request, target_dpi, preserve_natural),
            Stage::TwinHop {
                target_dpi,
                target_bounds,
                preserve_natural,
            } => self.finish_twin_hop(request, target_dpi, target_bounds, preserve_natural),
            Stage::Resizing(target, dpi) => self.finish_viewport_resize(request, target, dpi),
            Stage::Settle {
                target_dpi,
                monitor_dpi,
                owned_resize,
            } => self.settle_viewport(request, target_dpi, monitor_dpi, owned_resize),
            Stage::Frame { .. } => Ok(()),
        }
    }

    fn finish_twin_hop(
        &mut self,
        _request: Request,
        target_dpi: u32,
        target_bounds: [i32; 4],
        preserve_natural: bool,
    ) -> Result<()> {
        let source = self
            .viewport
            .source
            .as_mut()
            .context("viewport source retired")?;
        if source.resize.busy() {
            match source.take_resize_completion() {
                None => return Ok(()),
                Some(viewport_resize::Completion::Cancelled) => {
                    anyhow::bail!("twin monitor hop cancelled")
                }
                Some(viewport_resize::Completion::Resized {
                    result: Err(error), ..
                }) if error.is::<native::ResizeNotApplied>() => {
                    let pending = self.viewport.request.as_mut().expect("live request");
                    pending.stage = Stage::Display {
                        target_dpi: Some(target_dpi),
                        preserve_natural,
                    };
                    return Err(error.downcast::<native::ResizeNotApplied>().unwrap().0);
                }
                Some(_) => {}
            }
        }
        let snapshot = source.target.snapshot()?;
        let area = native::WorkArea::for_window(&source.target)?;
        let monitor_dpi = native::monitor_dpi(&source.target)?;
        let cur_bounds = [
            area.bounds.left,
            area.bounds.top,
            area.bounds.right,
            area.bounds.bottom,
        ];
        if cur_bounds != target_bounds || monitor_dpi != target_dpi {
            if source.console_origin.is_some() && !source.resize.busy() {
                // Async maximized-window migration may still be settling across
                // the physical->twin monitor boundary; wait within the request deadline.
                if snapshot.maximized {
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
            }
            // The app declined to leave its source monitor; proceed with normal
            // Adjusted sizing on its current monitor instead of looping until timeout.
            source.placement.rebaseline_after_twin_hop()?;
            source.modes.before_update(&source.target, false)?;
            let pending = self.viewport.request.as_mut().expect("live request");
            pending.stage = Stage::Display {
                target_dpi: None,
                preserve_natural,
            };
            let updated = *pending;
            self.observed = 0;
            return self.size_viewport(updated, None, preserve_natural);
        }
        if !window_layout_ready(&source.target, &snapshot, monitor_dpi)? {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        source.placement.rebaseline_after_twin_hop()?;
        source.modes.before_update(&source.target, false)?;
        let pending = self.viewport.request.as_mut().expect("live request");
        pending.stage = Stage::Display {
            target_dpi: Some(target_dpi),
            preserve_natural,
        };
        let updated = *pending;
        self.observed = 0;
        self.size_viewport(updated, Some(target_dpi), preserve_natural)
    }

    fn finish_viewport_resize(
        &mut self,
        request: Request,
        target_dpi: Option<u32>,
        dpi: u32,
    ) -> Result<()> {
        let source = self
            .viewport
            .source
            .as_mut()
            .context("viewport source retired")?;
        match source.take_resize_completion() {
            None => return Ok(()),
            Some(viewport_resize::Completion::Cancelled) => {
                anyhow::bail!("viewport resize cancelled")
            }
            Some(viewport_resize::Completion::Finished(Err(error))) => {
                if request.id.is_none() {
                    if transient_observation(&error) {
                        // The worker rejected its original snapshot before
                        // native entry. A later click must earn its own fit.
                        self.viewport.request = None;
                        return Ok(());
                    }
                    return Err(error.context("press placement preparation failed"));
                }
                // The setter can report a tracker race only before it calls
                // SetWindowPos. Refresh the target before attempting admission again.
                self.viewport.request.as_mut().expect("live request").stage = Stage::Display {
                    target_dpi,
                    preserve_natural: false,
                };
                return Err(error);
            }
            Some(viewport_resize::Completion::Finished(Ok(_))) => {}
            Some(viewport_resize::Completion::Resized {
                result: Err(error), ..
            }) => {
                if error.is::<native::ResizeNotApplied>() {
                    if request.id.is_none() {
                        // The press authorized exactly its original scene. Do
                        // not build a second plan from external movement.
                        self.viewport.request = None;
                        return Ok(());
                    }
                    let pending = self.viewport.request.as_mut().expect("live request");
                    pending.stage = Stage::Display {
                        target_dpi,
                        preserve_natural: false,
                    };
                    return Err(error.downcast::<native::ResizeNotApplied>().unwrap().0);
                }
                return Err(error);
            }
            Some(viewport_resize::Completion::Resized {
                result: Ok(()),
                applied,
            }) => {
                ensure!(
                    applied.is_some(),
                    "resize succeeded without a submission receipt"
                );
            }
        }
        self.viewport.request.as_mut().expect("live request").stage = Stage::Settle {
            target_dpi,
            monitor_dpi: dpi,
            owned_resize: true,
        };
        self.observed = 0;
        self.settle_viewport(request, target_dpi, dpi, true)
    }

    fn configure_viewport_display(&mut self, request: Request) -> Result<()> {
        if !matches!(self.poll_cleanup(false), CleanupResult::Complete) {
            return Ok(());
        }
        self.set_cleanup_wait("active selection");
        self.require_selected(request.connection, request.attachment)?;
        let twin = self.viewport.requested_workspace.clone();
        self.set_cleanup_wait("display topology");
        let (active_workspace, topology_changed) = if let Some(w) = &twin {
            let (translated, changed) = self.confirm_workspace_displays(request.connection, w)?;
            (Some(translated), changed)
        } else {
            ensure!(
                self.viewport.twins.is_none(),
                "this session owns a mirrored display topology"
            );
            (None, false)
        };
        if topology_changed
            && let Some(pending) = self.viewport.request.as_mut()
            && !pending.topology_extended
        {
            // Fresh virtual monitor arrival/CCD settlement gets its own bounded
            // window-migration budget instead of starving Stage::Display.
            pending.topology_extended = true;
            pending.deadline = Instant::now() + CHANGE_TIMEOUT;
        }
        self.viewport.active_workspace = active_workspace.clone();
        let is_console_twin = self
            .viewport
            .twins
            .as_ref()
            .is_some_and(WorkspaceTwins::is_console);
        if let Some(workspace) = &active_workspace {
            // Confirm that the target window's monitor (if already on a twin
            // monitor, or always in exclusive RDS mode) matches the applied
            // twin topology and that WM_DPICHANGED has settled BEFORE capturing
            // or updating PlacementLease. In coexisting console twin mode, a
            // window starting on a physical monitor is captured first (saving
            // its exact original physical placement) and then migrated onto the
            // matching twin monitor in `size_viewport`.
            let active = self.active.as_ref().context("attachment retired")?;
            let target = &active.view.window()?.target;
            let area = native::WorkArea::for_window(target)?;
            let on_physical = matches!(
                self.viewport.twins.as_ref(),
                Some(WorkspaceTwins::Console(console)) if !console.is_twin_device(&area.device)
            );
            if !on_physical {
                let monitor_dpi = native::monitor_dpi(target)?;
                if let Some(pending) = self.viewport.request.as_mut() {
                    pending.observed_dpi = Some(monitor_dpi);
                }
                let b = area.bounds;
                let matched = workspace.monitors.iter().any(|m| {
                    m.bounds == [b.left, b.top, b.right, b.bottom]
                        && crate::remote_display::twin_effective_dpi(m.dpi) == monitor_dpi
                });
                let snapshot = target.snapshot()?;
                if !matched {
                    self.set_cleanup_wait("window monitor match");
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
                if !window_layout_ready(target, &snapshot, monitor_dpi)? {
                    self.set_cleanup_wait("window DPI readiness");
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }
            }
        }
        self.set_cleanup_wait("catalog observation");
        self.require_observed()?;
        self.require_selected(request.connection, request.attachment)?;
        self.set_cleanup_wait("placement capture");
        let active = self.active.as_ref().context("attachment retired")?;
        let target = &active.view.window()?.target;
        if self.viewport.source.is_none() {
            let origin = if is_console_twin {
                self.console_origin_for(target)?
            } else {
                None
            };
            self.viewport.source = Some(Source::capture_with_origin(
                target,
                self.thread_id,
                false,
                origin,
            )?);
        }
        let source = self.viewport.source.as_mut().expect("retained source");
        ensure!(
            source.target.id() == target.id(),
            "viewport source differs from the selected root"
        );
        if request.dpi.is_some()
            && twin.is_none()
            && !source.prepare_route(&mut self.viewport.displays, &self.authority)?
        {
            return Ok(());
        }
        source.modes.before_update(
            target,
            source.display.is_none() && !source.route.owns_connector(),
        )?;
        source.placement.begin_update()?;
        let mut scale_changed = false;
        let (target_dpi, preserve_natural) =
            if let (Some(display), Some(requested)) = (&mut source.display, request.dpi) {
                let current = display.observe(&self.authority, Some(target))?;
                let selected = display.select_dpi(requested, current);
                let mut preserve_natural = false;
                if let Some(dpi) = selected.filter(|dpi| *dpi != current) {
                    if source.begin_viewport_scale(dpi)? == ResizePreparation::PreservedExternal {
                        preserve_natural = true;
                    } else if let Err(error) = source
                        .display
                        .as_mut()
                        .expect("retained display")
                        .request_dpi(&self.authority, dpi)
                    {
                        // A tracker race can only originate in the pre-IOCTL
                        // sample. Preserve the intent on uncertain device errors.
                        if transient_observation(&error) {
                            source.placement.cancel_scale();
                        }
                        return Err(error);
                    } else {
                        scale_changed = true;
                    }
                }
                (
                    if preserve_natural { None } else { selected },
                    preserve_natural,
                )
            } else {
                (None, false)
            };
        let pending = self
            .viewport
            .request
            .as_mut()
            .context("viewport retired during display configuration")?;
        pending.cleanup_wait = None;
        pending.scale_changed |= scale_changed;
        pending.stage = Stage::Display {
            target_dpi,
            preserve_natural,
        };
        let request = *pending;
        self.size_viewport(request, target_dpi, preserve_natural)
    }

    fn size_viewport(
        &mut self,
        request: Request,
        target_dpi: Option<u32>,
        preserve_natural: bool,
    ) -> Result<()> {
        if self.observation_recovery.is_some() {
            return Ok(());
        }
        self.require_observed()?;
        self.state
            .attachment(request.connection, request.attachment)?;
        let source = self
            .viewport
            .source
            .as_mut()
            .context("viewport source retired")?;
        let (monitor_dpi, area) = match &mut source.display {
            Some(display) => display.observe_viewport(&self.authority, &source.target)?,
            None => (
                native::monitor_dpi(&source.target)?,
                native::WorkArea::for_window(&source.target)?,
            ),
        };
        self.viewport
            .request
            .as_mut()
            .context("viewport retired during scale observation")?
            .observed_dpi = Some(monitor_dpi);
        let is_console_twin = self
            .viewport
            .twins
            .as_ref()
            .is_some_and(WorkspaceTwins::is_console);
        let twin_monitor = if let Some(workspace) = self.viewport.active_workspace.as_ref() {
            let b = area.bounds;
            let found = workspace.monitors.iter().find(|m| {
                m.bounds == [b.left, b.top, b.right, b.bottom]
                    && crate::remote_display::twin_effective_dpi(m.dpi) == monitor_dpi
            });
            if found.is_none() && !is_console_twin {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            found
        } else {
            None
        };
        let target_dpi = twin_monitor
            .map(|m| crate::remote_display::twin_effective_dpi(m.dpi))
            .or(target_dpi);
        let snapshot = source.target.snapshot()?;
        if let Some(target_dpi) = target_dpi
            && (monitor_dpi != target_dpi
                || !window_layout_ready(&source.target, &snapshot, monitor_dpi)?)
        {
            return Ok(());
        }
        ensure!(
            snapshot.visible && !snapshot.minimized,
            "source window is not visible"
        );
        // Move windows onto the twin monitor matching the viewer's anchor_origin:
        // - In coexisting console twin mode, ALWAYS migrate windows starting on
        //   a physical monitor (both normal and maximized) onto the twin display.
        // - In mixed-DPI twin workspaces, hop normal windows across twin monitors
        //   when DPI differs so rendering stays crisp 1:1 Adapted pixels.
        if !request.hopped
            && let Some(workspace) = self.viewport.active_workspace.as_ref()
            && let Some(desired) = twin_monitor_for_origin(workspace)
        {
            let desired_dpi = crate::remote_display::twin_effective_dpi(desired.dpi);
            let b = area.bounds;
            let needs_migration = twin_monitor.is_none() && is_console_twin;
            let needs_dpi_hop = !snapshot.maximized
                && desired.bounds != [b.left, b.top, b.right, b.bottom]
                && desired_dpi != monitor_dpi;
            if needs_migration || needs_dpi_hop {
                let dest_bounds = anyremote_windows_control::Rect {
                    left: desired.bounds[0],
                    top: desired.bounds[1],
                    right: desired.bounds[2],
                    bottom: desired.bounds[3],
                };
                let dest_work = anyremote_windows_control::Rect {
                    left: desired.work[0],
                    top: desired.work[1],
                    right: desired.work[2],
                    bottom: desired.work[3],
                };
                if snapshot.maximized && needs_migration {
                    let plan = plan_physical_return(
                        snapshot.window,
                        true,
                        monitor_dpi,
                        dest_work,
                        desired_dpi,
                        0,
                    );
                    crate::diagnostic!(
                        "migrating maximized window from physical monitor onto console twin monitor {:?}",
                        desired.bounds
                    );
                    apply_physical_return_async(source.target.hwnd(), plan);
                    let pending = self.viewport.request.as_mut().expect("live request");
                    pending.hopped = true;
                    pending.stage = Stage::TwinHop {
                        target_dpi: desired_dpi,
                        target_bounds: desired.bounds,
                        preserve_natural,
                    };
                    return Ok(());
                }
                if !snapshot.maximized
                    && let Ok(dest_area) = native::WorkArea::for_rect(dest_bounds)
                    && dest_area.bounds == dest_bounds
                {
                    let client_offset = [
                        i64::from(snapshot.window.left) - i64::from(snapshot.client.left),
                        i64::from(snapshot.window.top) - i64::from(snapshot.client.top),
                    ];
                    let anchor = [
                        i64::from(workspace.anchor_origin[0]) + client_offset[0],
                        i64::from(workspace.anchor_origin[1]) + client_offset[1],
                    ];
                    let current_extent = [
                        i32::try_from(snapshot.window.width()).unwrap_or(1).max(1),
                        i32::try_from(snapshot.window.height()).unwrap_or(1).max(1),
                    ];
                    if let Ok(outer) = native::fit_outer_rect(anchor, current_extent, dest_work)
                        && let Ok(plan) = native::ResizePlan::fit_to(
                            &snapshot,
                            [
                                snapshot.client.width().clamp(64, 8192),
                                snapshot.client.height().clamp(64, 8192),
                            ],
                            area,
                            dest_work,
                        )
                    {
                        let mut hop_plan = plan;
                        hop_plan.outer = outer;
                        if source.start_twin_hop(
                            hop_plan,
                            dest_area,
                            desired_dpi,
                            request.deadline,
                        )? == ResizeStart::Submitted
                        {
                            let pending = self.viewport.request.as_mut().expect("live request");
                            pending.hopped = true;
                            pending.stage = Stage::TwinHop {
                                target_dpi: desired_dpi,
                                target_bounds: desired.bounds,
                                preserve_natural,
                            };
                            return Ok(());
                        }
                    }
                }
            }
        }
        let size = request.dpi.map_or(request.size, |dpi| {
            physical_extent(request.size, monitor_dpi, dpi)
        });
        if !preserve_natural
            && !native::is_monitor_fullscreen(&source.target, &snapshot)
            && let Some(size) = viewport_resize_size(
                &snapshot,
                crate::window_frame::read(&source.target, &snapshot, monitor_dpi),
                size,
                request.initial_fixed.unwrap_or(false),
            )
        {
            let plan = if let Some(monitor) = twin_monitor {
                let [left, top, right, bottom] = monitor.work;
                let work = anyremote_windows_control::Rect {
                    left,
                    top,
                    right,
                    bottom,
                };
                native::ResizePlan::fit_to(
                    &snapshot,
                    size,
                    area,
                    native::fit_for_invisible_frame(&snapshot, work),
                )?
            } else {
                native::ResizePlan::fit_to(
                    &snapshot,
                    size,
                    area,
                    native::fit_for_invisible_frame(&snapshot, area.work),
                )?
            };
            if source.start_viewport_resize(plan, request.deadline)? == ResizeStart::Submitted {
                let pending = self.viewport.request.as_mut().expect("live request");
                pending.stage = Stage::Resizing(target_dpi, monitor_dpi);
                return Ok(());
            }
        }
        // Advance before the first post-write read. A transient snapshot
        // invalidation can only repeat observation, never the native write.
        self.viewport
            .request
            .as_mut()
            .context("viewport retired during resize")?
            .stage = Stage::Settle {
            target_dpi,
            monitor_dpi,
            owned_resize: false,
        };
        self.observed = 0;
        self.settle_viewport(request, target_dpi, monitor_dpi, false)
    }

    fn settle_viewport(
        &mut self,
        request: Request,
        target_dpi: Option<u32>,
        monitor_dpi: u32,
        owned_resize: bool,
    ) -> Result<()> {
        self.require_observed()?;
        self.state
            .attachment(request.connection, request.attachment)?;
        let source = self
            .viewport
            .source
            .as_mut()
            .context("viewport source retired")?;
        source.record_viewport_settled(owned_resize)?;
        let pixels_invalidated =
            owned_resize || request.hopped || request.topology_extended || request.scale_changed;
        let floor = if pixels_invalidated {
            // Reopen WGC after any display, DPI, monitor-hop, or resize change
            // so stale pre-transition pixels cannot satisfy Stage::Frame.
            self.window_capture_barrier(request.connection, request.attachment)?
        } else {
            // Pure no-op viewport: monitor, DPI, and size are unchanged. Retire
            // old mappings and request a fresh IDR without tearing down WGC.
            self.window_frame_barrier(request.connection, request.attachment)?
        };
        self.viewport
            .request
            .as_mut()
            .context("viewport retired during observation")?
            .stage = Stage::Frame {
            target_dpi,
            monitor_dpi,
            floor,
        };
        Ok(())
    }

    pub(super) fn confirm_viewport_frame(&mut self, frame: &VideoFrame) {
        let Some(request) = self.viewport.request else {
            return;
        };
        let Stage::Frame {
            target_dpi,
            floor,
            monitor_dpi,
        } = request.stage
        else {
            return;
        };
        if frame.header.attachment != request.attachment || frame.header.mapping_id < floor {
            return;
        }
        let result = (|| -> Result<Option<ServerEvent>> {
            ensure!(
                Instant::now() < request.deadline,
                "viewport capture timed out"
            );
            self.state
                .attachment(request.connection, request.attachment)?;
            ensure!(self.authority.allowed(), "viewport authority retired");
            let source = self
                .viewport
                .source
                .as_mut()
                .context("viewport source retired")?;
            let ViewMapping::Window {
                window_id,
                geometry,
                ..
            } = &frame.header.mapping
            else {
                anyhow::bail!("expected an APP frame");
            };
            let snapshot = source.target.snapshot()?;
            let actual = match &mut source.display {
                // A preserved scale request still owns this connector. Never
                // accept a same-DPI frame from a different display path/epoch.
                Some(display) => display.observe(&self.authority, Some(&source.target))?,
                None => native::monitor_dpi(&source.target)?,
            };
            let observed = crate::window_stream::geometry(&snapshot, geometry.capture_origin);
            ensure!(
                *window_id == source.target.id().value(),
                "viewport root changed"
            );
            if *geometry != observed {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            ensure!(
                actual == monitor_dpi
                    && (target_dpi.is_none()
                        || window_layout_ready(&source.target, &snapshot, actual)?),
                "source viewport changed during capture"
            );
            let size = [snapshot.client.width(), snapshot.client.height()];
            let Some(id) = request.id else {
                return Ok(None);
            };
            let workspace_origin = self
                .viewport
                .twins
                .as_ref()
                .map_or([0, 0], WorkspaceTwins::offset);
            let reply = if let Some(client_dpi) = request.dpi {
                ServerEvent::WindowViewport {
                    request_id: id,
                    attachment: request.attachment,
                    size,
                    window_dpi: snapshot.dpi,
                    monitor_dpi: actual,
                    mode: viewport_mode(target_dpi, client_dpi),
                    min_mapping_id: frame.header.mapping_id,
                    workspace_origin,
                }
            } else {
                ServerEvent::Resized {
                    request_id: id,
                    attachment: request.attachment,
                    size,
                }
            };
            reply.validate()?;
            if let Some(display) = &mut source.display
                && target_dpi.is_some()
            {
                display.confirm_dpi(&self.authority, &source.target, actual)?;
            }
            Ok(Some(reply))
        })();
        match result {
            Ok(event) => {
                self.advance_input_scene("window viewport completed");
                self.viewport.request = None;
                if let Some(event) = event {
                    self.control_event(request.connection, event);
                }
            }
            Err(error) if transient_observation(&error) && Instant::now() < request.deadline => {
                if let Some(active) = &mut self.active {
                    active.view.request_keyframe();
                }
            }
            Err(error) => self.fail_viewport(request, error.context("confirm captured viewport")),
        }
    }

    fn fail_viewport(&mut self, request: Request, error: anyhow::Error) {
        self.advance_input_scene("window viewport failed");
        // Observation can itself retire a source and settle this request.
        let Some(current) = self.viewport.request.take() else {
            return;
        };
        crate::diagnostic!(
            "viewport failed: attachment={} stage={:?} requested_dpi={:?} observed_dpi={:?} error={error:#}",
            request.attachment,
            current.stage,
            request.dpi,
            current.observed_dpi
        );
        let failure = Self::failure(ErrorCode::Platform, format!("{error:#}"));
        if let Some(id) = request.id {
            self.control_event(
                request.connection,
                ServerEvent::Error {
                    request_id: id,
                    attachment: Some(request.attachment),
                    error: failure.clone(),
                },
            );
        }
        if !matches!(current.stage, Stage::Admission) && self.viewport.source.is_some() {
            self.retire_unsolicited(RetirementReason::Failure(failure));
        }
    }

    pub(super) fn retire_viewport(&mut self, connection: u64, attachment: u64) -> Result<bool> {
        self.advance_input_scene("window viewport retired");
        self.cancel_window_mode(connection, attachment);
        if let Some(request) = self.viewport.request.take()
            && let Some(id) = request.id
        {
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id: id,
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::SourceClosed, "viewport attachment retired"),
                },
            );
        }
        let Some(source) = &mut self.viewport.source else {
            return Ok(false);
        };
        if self.state.snapshot().lease == LeaseState::Available {
            self.state.claim_control(connection, attachment)?;
        }
        source.retiring = true;
        if let Some(write) = &source.layout_write {
            write.store(true, std::sync::atomic::Ordering::Release);
        }
        source.resize.cancel();
        source.modes.worker.cancel();
        Ok(true)
    }

    /// Retires the closing origin window's viewport placement without advancing
    /// `input_scene_generation` or touching `SessionState::lease`, so an active
    /// `RetainedDrag` carried by a same-thread sibling continues uninterrupted.
    /// Moving `self.viewport.source` into `self.viewport.parked.sources` clears
    /// `self.viewport.busy()` immediately while guaranteeing placement cleanup
    /// completes synchronously (for closed HWNDs) or via `advance_parked_placements`.
    pub(super) fn retire_viewport_for_retained_drag(&mut self, connection: u64, attachment: u64) {
        self.cancel_window_mode_preserving_scene(connection, attachment);
        if let Some(request) = self.viewport.request.take()
            && let Some(id) = request.id
        {
            self.control_event(
                connection,
                ServerEvent::Error {
                    request_id: id,
                    attachment: Some(attachment),
                    error: Self::failure(ErrorCode::SourceClosed, "viewport attachment retired"),
                },
            );
        }
        let Some(mut source) = self.viewport.source.take() else {
            return;
        };
        source.retiring = true;
        if let Some(write) = &source.layout_write {
            write.store(true, std::sync::atomic::Ordering::Release);
        }
        source.resize.cancel();
        source.modes.worker.cancel();
        self.viewport.parked.sources.insert(attachment, source);
        let _ = self.retire_parked_placement(attachment);
    }

    pub(super) fn restore_viewport(&mut self) -> CleanupResult {
        let Some(source) = self.viewport.source.as_mut() else {
            return CleanupResult::Complete;
        };
        let console = match self.viewport.twins.as_mut() {
            Some(WorkspaceTwins::Console(console)) => Some(console),
            _ => None,
        };
        let result = source.cleanup(&self.authority, console);
        if result == CleanupResult::Complete {
            self.viewport.source = None;
            self.maybe_depart_idle_console_twins();
        }
        result
    }
}

impl Source {
    pub(super) fn restore_deadline(&self) -> Option<Instant> {
        let placement = self.placement.restore_deadline();
        let console = match self.console_return {
            ConsoleReturnState::Submitted { deadline } => Some(deadline),
            ConsoleReturnState::Idle => None,
        };
        match (placement, console) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn begin_viewport_scale(&mut self, dpi: u32) -> Result<ResizePreparation> {
        let prepared = self.placement.begin_scale(dpi)?;
        if prepared == ResizePreparation::PreservedExternal {
            self.modes.preserve_external();
        }
        Ok(prepared)
    }

    fn start_twin_hop(
        &mut self,
        plan: native::ResizePlan,
        destination: native::WorkArea,
        destination_dpi: u32,
        deadline: Instant,
    ) -> Result<ResizeStart> {
        if self
            .placement
            .prepare_placement(&plan, Some((destination, destination_dpi)))?
            == ResizePreparation::PreservedExternal
        {
            self.modes.preserve_external();
            return Ok(ResizeStart::PreservedExternal);
        }
        if plan.is_noop() {
            self.placement.cancel_resize();
            return Ok(ResizeStart::Unchanged);
        }
        if let Err(error) = self.resize.submit(&self.target, plan, None, deadline) {
            self.placement.cancel_resize();
            return Err(error);
        }
        Ok(ResizeStart::Submitted)
    }

    fn start_viewport_resize(
        &mut self,
        plan: native::ResizePlan,
        deadline: Instant,
    ) -> Result<ResizeStart> {
        let transition = self.placement.resize_dpi_transition();
        if self.placement.prepare_resize_plan(&plan)? == ResizePreparation::PreservedExternal {
            self.modes.preserve_external();
            return Ok(ResizeStart::PreservedExternal);
        }
        // Even a no-op must verify the earlier placement owner before settling.
        // Cancel only this newly prepared marker: no native write was queued.
        if plan.is_noop() {
            self.placement.cancel_resize();
            return Ok(ResizeStart::Unchanged);
        }
        if let Err(error) = self.resize.submit(&self.target, plan, transition, deadline) {
            self.placement.cancel_resize();
            return Err(error);
        }
        Ok(ResizeStart::Submitted)
    }

    pub(super) fn cleanup(
        &mut self,
        authority: &Authority,
        console: Option<&mut ConsoleTwinDisplays>,
    ) -> CleanupResult {
        if let Some(write) = &self.layout_write {
            write.store(true, std::sync::atomic::Ordering::Release);
            return pending_restore();
        }
        let outcome = if let (Some(origin), Some(console)) = (self.console_origin, console) {
            self.restore_console_twin(authority, origin, console)
        } else {
            self.restore(authority)
        };
        match outcome {
            Ok(
                outcome @ (RestoreStatus::Restored
                | RestoreStatus::PreservedExternal
                | RestoreStatus::PreservedMaximized
                | RestoreStatus::AuthorityLost
                | RestoreStatus::Closed),
            ) => {
                crate::diagnostic!("viewport retirement: {outcome:?}");
                CleanupResult::Complete
            }
            Ok(_) => pending_restore(),
            Err(error) => CleanupResult::Pending {
                error: Runtime::failure(
                    ErrorCode::CleanupPending,
                    format!("restore viewport: {error:#}"),
                ),
            },
        }
    }

    fn restore_console_twin(
        &mut self,
        authority: &Authority,
        origin: ConsoleOrigin,
        console: &mut ConsoleTwinDisplays,
    ) -> Result<RestoreStatus> {
        if self.resize.busy() && self.take_resize_completion().is_none() {
            return Ok(RestoreStatus::Pending(
                viewport_placement::PendingReason::NativeWrite,
            ));
        }
        if self.modes.pending()
            && let Ok(false) = self.modes.poll_for_console_cleanup(&self.target)
        {
            return Ok(RestoreStatus::Pending(
                viewport_placement::PendingReason::NativeWrite,
            ));
        }
        if !authority.check_placement_cleanup()? {
            return Ok(RestoreStatus::AuthorityLost);
        }
        let snapshot = match self.target.snapshot() {
            Ok(s) => s,
            Err(anyremote_windows_control::Error::StaleTarget) => {
                return Ok(RestoreStatus::Closed);
            }
            Err(anyremote_windows_control::Error::StateChanged) => {
                return Ok(RestoreStatus::Pending(
                    viewport_placement::PendingReason::Observation,
                ));
            }
            Err(err) => return Err(err.into()),
        };
        if !snapshot.visible || snapshot.minimized {
            return Ok(RestoreStatus::PreservedExternal);
        }
        let area = match native::WorkArea::for_window(&self.target) {
            Ok(a) => a,
            Err(_) => {
                return Ok(RestoreStatus::Pending(
                    viewport_placement::PendingReason::Observation,
                ));
            }
        };
        if !console.is_twin_device(&area.device) {
            return Ok(match self.console_return {
                ConsoleReturnState::Submitted { .. } => RestoreStatus::Restored,
                ConsoleReturnState::Idle => RestoreStatus::PreservedExternal,
            });
        }
        match self.console_return {
            ConsoleReturnState::Submitted { deadline } => {
                if Instant::now() >= deadline {
                    crate::diagnostic!(
                        "console twin physical return timed out; leaving window cleanup"
                    );
                    return Ok(RestoreStatus::PreservedExternal);
                }
                Ok(RestoreStatus::Pending(
                    viewport_placement::PendingReason::NativeWrite,
                ))
            }
            ConsoleReturnState::Idle => {
                let current_dpi = native::monitor_dpi(&self.target).unwrap_or(96);
                let plan = match origin {
                    ConsoleOrigin::Physical {
                        device,
                        window,
                        maximized,
                    } => {
                        if let Some(phys_work) = console.physical_work_for_device(&device) {
                            let (_, target_dpi) = console
                                .physical_return_target(Some(&device))
                                .unwrap_or((phys_work, 96));
                            if maximized {
                                plan_physical_return(
                                    snapshot.window,
                                    true,
                                    current_dpi,
                                    phys_work,
                                    target_dpi,
                                    0,
                                )
                            } else {
                                let w = i32::try_from(window.width()).unwrap_or(800).max(64);
                                let h = i32::try_from(window.height()).unwrap_or(600).max(64);
                                let fitted = native::fit_outer_rect(
                                    [i64::from(window.left), i64::from(window.top)],
                                    [w, h],
                                    phys_work,
                                )
                                .unwrap_or(window);
                                PhysicalReturnPlan::Normal { outer: fitted }
                            }
                        } else {
                            let (target_work, target_dpi) = console.physical_return_target(None)?;
                            let slot = console.next_cascade_slot();
                            plan_physical_return(
                                snapshot.window,
                                snapshot.maximized,
                                current_dpi,
                                target_work,
                                target_dpi,
                                slot,
                            )
                        }
                    }
                    ConsoleOrigin::BornOnTwin => {
                        let (target_work, target_dpi) = console.physical_return_target(None)?;
                        let slot = console.next_cascade_slot();
                        plan_physical_return(
                            snapshot.window,
                            snapshot.maximized,
                            current_dpi,
                            target_work,
                            target_dpi,
                            slot,
                        )
                    }
                };
                crate::diagnostic!(
                    "returning window from console twin to physical monitor: {plan:?}"
                );
                apply_physical_return_async(self.target.hwnd(), plan);
                self.console_return = ConsoleReturnState::Submitted {
                    deadline: Instant::now() + Duration::from_secs(2),
                };
                Ok(RestoreStatus::Pending(
                    viewport_placement::PendingReason::NativeWrite,
                ))
            }
        }
    }
}

pub(super) fn transient_observation(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<anyremote_windows_control::Error>(),
        Some(anyremote_windows_control::Error::StateChanged)
    )
}

impl Source {
    fn take_resize_completion(&mut self) -> Option<viewport_resize::Completion> {
        use viewport_resize::Completion;
        let completion = self.resize.try_complete()?;
        match &completion {
            Completion::Finished(Ok(measured)) => self.placement.resize_completed(*measured),
            Completion::Cancelled => self.placement.cancel_resize(),
            Completion::Finished(Err(error)) if transient_observation(error) => {
                self.placement.cancel_resize()
            }
            Completion::Finished(Err(_)) => self.placement.resize_failed(),
            Completion::Resized {
                applied: Some(applied),
                ..
            } => self.placement.resize_plan_completed(*applied),
            Completion::Resized {
                result: Err(error),
                applied: None,
            } if error.is::<native::ResizeNotApplied>() => self.placement.cancel_resize(),
            Completion::Resized { applied: None, .. } => self.placement.resize_failed(),
        }
        Some(completion)
    }

    fn restore(&mut self, authority: &Authority) -> Result<RestoreStatus> {
        let result = if self.modes.required() {
            self.restore_mode_viewport(authority)
        } else {
            self.restore_route(authority)
        };
        match result {
            Err(error) if error.is::<EpochEnded>() => Ok(RestoreStatus::AuthorityLost),
            other => other,
        }
    }

    fn restore_placement(&mut self, authority: &Authority) -> Result<RestoreStatus> {
        // A queued resize may have entered the target window procedure when
        // the attachment retired. It can still change the window on return.
        if self.resize.busy() && self.take_resize_completion().is_none() {
            return Ok(RestoreStatus::Pending(
                viewport_placement::PendingReason::NativeWrite,
            ));
        }
        // An ended epoch can make the old window tracker unreadable. Establish
        // permission before consulting window geometry from that desktop.
        if !placement_permission(&mut self.display, authority)? {
            return Ok(RestoreStatus::AuthorityLost);
        }
        // Capture the last managed geometry before Windows returns the display
        // to its original scale. This step only observes the window.
        if !self.frozen {
            let frozen = self
                .placement
                .freeze_restore(|| placement_permission(&mut self.display, authority))?;
            if matches!(frozen, RestoreStatus::Pending(_)) {
                return Ok(frozen);
            }
            self.frozen = true;
        }
        if let Some(display) = &mut self.display
            && let Err(error) = display.restore(authority)
        {
            if error.is::<EpochEnded>() {
                // The dedicated display grant is gone. A window that
                // followed the user back to the console belongs to them.
                return Ok(RestoreStatus::AuthorityLost);
            }
            return Err(error);
        }
        let expect_display_rollback = self.display.is_some();
        self.placement
            .restore_after_display(expect_display_rollback, || {
                placement_permission(&mut self.display, authority)
            })
    }
}

#[cfg(test)]
thread_local! {
    // Private non-input-desktop tests explicitly supply the same-epoch grant.
    // Native target identity, placement writes and readback remain unmodified.
    static TEST_PLACEMENT_PERMISSION: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn placement_permission(display: &mut Option<Controller>, authority: &Authority) -> Result<bool> {
    #[cfg(test)]
    if display.is_none()
        && let Some(allowed) = TEST_PLACEMENT_PERMISSION.get()
    {
        return Ok(allowed);
    }
    if !authority.check_placement_cleanup()? {
        return Ok(false);
    }
    let Some(display) = display else {
        return Ok(true);
    };
    match display.check_restore_authority(authority) {
        Ok(()) => Ok(true),
        Err(error) if error.is::<EpochEnded>() => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_window_extent_uses_actual_monitor_dpi_and_rounds_once() {
        assert_eq!(physical_extent([1200, 900], 144, 144), [1200, 900]);
        assert_eq!(physical_extent([1001, 601], 144, 192), [751, 451]);
        assert_eq!(physical_extent([64, 8192], 480, 96), [320, 8192]);
    }

    #[test]
    fn nonstandard_client_dpi_uses_negotiated_density_for_native_source_pixels() {
        assert_eq!(viewport_mode(Some(120), 128), WindowViewportMode::Adjusted);
        assert_eq!(physical_extent([840, 580], 120, 128), [788, 544]);
        assert_eq!(viewport_mode(Some(128), 128), WindowViewportMode::Adapted);
        assert_eq!(viewport_mode(None, 128), WindowViewportMode::Preserved);
    }

    #[test]
    fn twin_monitor_for_origin_picks_containing_or_nearest_monitor() {
        let workspace = anyremote_session::ViewerWorkspace {
            monitors: vec![
                anyremote_session::WorkspaceMonitor {
                    bounds: [0, 0, 2880, 1920],
                    work: [0, 0, 2880, 1824],
                    dpi: 192,
                },
                anyremote_session::WorkspaceMonitor {
                    bounds: [2880, 0, 4800, 1080],
                    work: [2880, 0, 4800, 1040],
                    dpi: 96,
                },
            ],
            anchor_origin: [3000, 100],
        };
        assert_eq!(twin_monitor_for_origin(&workspace).unwrap().dpi, 96);
        let overhang = anyremote_session::ViewerWorkspace {
            anchor_origin: [3500, 1200],
            ..workspace.clone()
        };
        assert_eq!(twin_monitor_for_origin(&overhang).unwrap().dpi, 96);
        let primary = anyremote_session::ViewerWorkspace {
            anchor_origin: [-8, 100],
            ..workspace
        };
        assert_eq!(twin_monitor_for_origin(&primary).unwrap().dpi, 192);
    }

    #[test]
    fn transient_observation_recognizes_bail_and_ensure_state_changed() {
        let via_bail: Result<()> =
            (|| anyhow::bail!(anyremote_windows_control::Error::StateChanged))();
        let via_ensure: Result<()> = (|| {
            ensure!(false, anyremote_windows_control::Error::StateChanged);
            Ok(())
        })();
        let via_into: anyhow::Error = anyremote_windows_control::Error::StateChanged.into();
        assert!(transient_observation(&via_bail.unwrap_err()));
        assert!(transient_observation(&via_ensure.unwrap_err()));
        assert!(transient_observation(&via_into));
    }
}

#[cfg(test)]
#[path = "viewport/fixed_tests.rs"]
mod fixed_tests;
