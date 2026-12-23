//! Arrange only presented, attached independent APP roots. This transaction
//! owns geometry through the same placement leases as the viewport. It grants
//! no input, focus, shell or data-transfer rights at the new coordinates.
use super::*;
use crate::native::{ResizePlan, WorkArea};
use anyremote_session::MappedWindowLayoutEntry as Entry;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc as channel,
};
use windows::Win32::Foundation::POINT;
#[path = "layout/native.rs"]
mod batch;
mod geometry;
#[cfg(test)]
mod tests;
use batch::Member;

pub(super) struct Receipt {
    connection: u64,
    generation: u64,
    members: Vec<Member>,
    placement: Placement,
}

pub(super) struct PendingLayout {
    pub(super) connection: u64,
    pub(super) request: RequestId,
    generation: u64,
    pub(super) anchor: u64,
    entries: Vec<Entry>,
    workspace: Option<anyremote_session::ViewerWorkspace>,
    pub(super) deadline: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    Arrange,
    Observe,
    Twin,
}

pub(super) struct Transaction {
    placement: Placement,
    connection: u64,
    request: RequestId,
    anchor: u64,
    generation: u64,
    members: Vec<Member>,
    cancelled: Arc<AtomicBool>,
    pub(super) deadline: Option<Instant>,
    completion: channel::Receiver<(bool, Result<()>)>,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Viewports {
    fn layout_source(&mut self, anchor: u64, attachment: u64) -> Option<&mut Source> {
        if attachment == anchor {
            self.source.as_mut()
        } else {
            self.parked.sources.get_mut(&attachment)
        }
    }

    fn prepare_layout_member(
        &mut self,
        anchor: u64,
        member: &Member,
        thread: u32,
        authority: &Authority,
        cancel: &Arc<AtomicBool>,
    ) -> Result<()> {
        let id = member.entry.attachment;
        if self.layout_source(anchor, id).is_none() {
            let console_origin = match self.twins.as_ref() {
                Some(WorkspaceTwins::Console(console)) => {
                    let area = WorkArea::for_window(&member.target)?;
                    let snap = member.target.snapshot()?;
                    if console.is_twin_device(&area.device) {
                        Some(ConsoleOrigin::BornOnTwin)
                    } else {
                        Some(ConsoleOrigin::Physical {
                            device: area.device,
                            window: snap.window,
                            maximized: snap.maximized,
                        })
                    }
                }
                _ => None,
            };
            let captured =
                Source::capture_with_origin(&member.target, thread, false, console_origin)?;
            if id == anchor {
                self.source = Some(captured);
            } else {
                self.parked.sources.insert(id, captured);
            }
        }
        let source = self.layout_source(anchor, id).unwrap();
        ensure!(
            source.target.id() == member.target.id()
                && !source.retiring
                && !source.frozen
                && !source.resize.busy()
                && !source.modes.pending()
                && source.layout_write.is_none(),
            "layout member is changing"
        );
        if let Some(display) = &mut source.display {
            display.observe(authority, Some(&source.target))?;
        }
        source.modes.before_update(
            &source.target,
            source.display.is_none() && !source.route.owns_connector(),
        )?;
        source.placement.begin_update()?;
        ensure!(
            source
                .placement
                .prepare_placement(&member.plan, member.destination)?
                == ResizePreparation::Prepared,
            "source changed before layout submission"
        );
        source.layout_write = Some(cancel.clone());
        Ok(())
    }

    fn finish_layout_members(
        &mut self,
        anchor: u64,
        members: &[Member],
        applied: bool,
    ) -> Result<()> {
        let mut first_error = None;
        for m in members {
            let Some(source) = self.layout_source(anchor, m.entry.attachment) else {
                continue;
            };
            if source.layout_write.take().is_none() {
                continue;
            }
            if !applied || m.plan.is_noop() {
                source.placement.cancel_resize();
                continue;
            }
            source
                .placement
                .resize_plan_completed(viewport_resize::ResizeReceipt {
                    submitted: m.plan.outer,
                    client: m.plan.client,
                    measured: None,
                });
            if let Err(error) = source.record_viewport_applied() {
                // A later external move cannot be adopted by this transaction.
                // For teardown the completed plan still describes exactly the
                // one position that can legitimately be restored.
                if !source.retiring {
                    source.placement.cancel_resize();
                }
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Runtime {
    fn checked_layout(&self, connection: u64, anchor: u64) -> Result<&Receipt> {
        self.require_selected(connection, anchor)?;
        let receipt = self
            .viewport
            .layout_receipt
            .as_ref()
            .filter(|r| {
                r.connection == connection && r.members.iter().any(|m| m.entry.attachment == anchor)
            })
            .context("no acknowledged layout for this selection")?;
        for member in &receipt.members {
            let id = self
                .state
                .attachment(connection, member.entry.attachment)?
                .target
                .window_id();
            ensure!(
                id == Some(member.target.id().value()),
                "layout attachment was replaced"
            );
        }
        Ok(receipt)
    }

    pub(in crate::runtime) fn active_layout_generation(
        &self,
        connection: u64,
        anchor: u64,
    ) -> Option<u64> {
        self.checked_layout(connection, anchor)
            .ok()
            .map(|layout| layout.generation)
    }

    pub(in crate::runtime) fn landing_generation(
        &self,
        connection: u64,
        anchor: u64,
    ) -> Option<u64> {
        let layout = self.checked_layout(connection, anchor).ok()?;
        batch::geometry_intact(&layout.members, layout.placement).ok()?;
        Some(layout.generation)
    }

    pub(in crate::runtime) fn is_mapped_root(
        &self,
        connection: u64,
        target: &TrackedWindow,
    ) -> bool {
        if let Some(active) = &self.active
            && active.identity.connection_id == connection
            && let Ok(view) = active.view.window()
            && view.target.id() == target.id()
        {
            return true;
        }
        self.parallel
            .parked
            .values()
            .any(|p| p.identity.connection_id == connection && p.target.id() == target.id())
    }

    pub(in crate::runtime) fn mapped_family_ids(
        &self,
        connection: u64,
    ) -> Vec<anyremote_windows_control::WindowId> {
        let mut roots = Vec::new();
        if let Some(active) = &self.active
            && active.identity.connection_id == connection
            && let Ok(view) = active.view.window()
        {
            roots.push(view.target.id());
        }
        for passive in self.parallel.parked.values() {
            if passive.identity.connection_id == connection {
                roots.push(passive.target.id());
            }
        }
        let mut family_ids = roots.clone();
        for root in roots {
            if let Ok(members) = self.catalog.family(root.value()) {
                for member in members {
                    if !family_ids.contains(&member.target.id()) {
                        family_ids.push(member.target.id());
                    }
                }
            }
        }
        family_ids
    }

    /// When the physical work area cannot reproduce the client's spacing, two
    /// mapped roots may overlap at a pixel which is exposed on the client.
    /// Keep the original source foreground/capture; reveal only a member
    /// obscured by another strong member of this same acknowledged layout
    /// or an eligible desktop peer.
    pub(in crate::runtime) fn reveal_workspace_member(
        &self,
        connection: u64,
        anchor: u64,
        generation: Option<u64>,
        target: &TrackedWindow,
        point: anyremote_windows_control::ScreenPoint,
    ) -> Result<()> {
        self.require_selected(connection, anchor)?;
        ensure!(
            self.ordinary_desktop_ready()
                && self.display_fault.is_none()
                && !self.display_targets.is_empty(),
            "drag workspace unavailable"
        );
        let _physical = native::PhysicalPixels::new()?;
        let pixel = POINT {
            x: point.x,
            y: point.y,
        };
        // SAFETY: read-only desktop hit test at the actual reachable pixel.
        let root = unsafe { GetAncestor(WindowFromPoint(pixel), GA_ROOT) };
        if root == target.hwnd() {
            return Ok(());
        }
        let Some(blocker) = self
            .catalog
            .members
            .values()
            .find(|m| m.target.hwnd() == root)
        else {
            return Ok(());
        };
        if let Some(generation) = generation {
            let receipt = self.checked_layout(connection, anchor)?;
            ensure!(receipt.generation == generation, "workspace layout changed");
            if !receipt
                .members
                .iter()
                .any(|m| m.target.id() == blocker.target.id())
            {
                return Ok(());
            }
        } else if !self.workspace_drag
            && !self.desktop_authorized
            && !self.is_mapped_root(connection, &blocker.target)
        {
            return Ok(());
        }
        target.validate()?;
        blocker.target.validate()?;
        ensure!(
            native::desktop_windows::permits_drag_landing(&blocker.target)?,
            "landing is covered by an ineligible root"
        );
        // SAFETY: neither position, size, focus nor topmost band changes.
        // An asynchronous request cannot block the actor on an application.
        unsafe {
            SetWindowPos(
                target.hwnd(),
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            )
        }?;
        // Deliver input only after Windows itself reports the new identity.
        // The normal bounded held-input queue rechecks the actual capture,
        // mapping and hit on its observation wake before sending anything.
        // SAFETY: repeat the physical read-only hit test after the ordering request.
        if unsafe { GetAncestor(WindowFromPoint(pixel), GA_ROOT) } != target.hwnd() {
            return Err(hit_test::awaiting_drop_target());
        }
        Ok(())
    }

    /// Resolve the destination's own presented pixel. A local gap has no
    /// eligible screen destination, even if the source happens to hold capture.
    pub(in crate::runtime) fn layout_pixel(
        &self,
        connection: u64,
        anchor: u64,
        generation: Option<u64>,
        over: Option<anyremote_session::MappedPointerPoint>,
    ) -> Result<Option<(TrackedWindow, anyremote_windows_control::ScreenPoint)>> {
        let _dpi = native::PhysicalPixels::new()?;
        let destination = self.layout_destination(connection, anchor, generation, over)?;
        Ok(destination.filter(|(target, p)| {
            let point = POINT { x: p.x, y: p.y };
            // SAFETY: query the hit root on the current input desktop in physical pixels.
            unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) == target.hwnd() }
        }))
    }

    /// Resolve a captured frame pixel even when the window extends beyond an
    /// output. The caller validates the native hit at the pixel it will deliver.
    pub(in crate::runtime) fn layout_destination(
        &self,
        connection: u64,
        anchor: u64,
        generation: Option<u64>,
        over: Option<anyremote_session::MappedPointerPoint>,
    ) -> Result<Option<(TrackedWindow, anyremote_windows_control::ScreenPoint)>> {
        use anyremote_windows_control::ScreenPoint;
        self.require_selected(connection, anchor)?;
        let _dpi = native::PhysicalPixels::new()?;
        let Some(over) = over else { return Ok(None) };
        let destination = self.state.attachment(connection, over.attachment)?;
        let id = destination
            .target
            .window_id()
            .context("landing is not a window")?;
        let stream = if over.attachment == anchor {
            &self
                .active
                .as_ref()
                .context("source retired")?
                .view
                .window()?
                .stream
        } else {
            &self
                .parallel
                .parked
                .get(&over.attachment)
                .context("destination detached")?
                .stream
        };
        let (target, current) = stream.layout_root(over.mapping_id)?;
        ensure!(target.id().value() == id, "landing attachment changed");
        if let Some(generation) = generation {
            let layout = self.checked_layout(connection, anchor)?;
            ensure!(layout.generation == generation, "layout generation changed");
            let member = layout
                .members
                .iter()
                .find(|m| m.entry.attachment == over.attachment)
                .context("destination is outside the acknowledged layout")?;
            ensure!(
                target.id() == member.target.id()
                    && current.window == member.plan.outer
                    && (layout.placement != Placement::Observe
                        || (member.plan.matches_observed_geometry(&current)
                            && WorkArea::for_window(&target)? == member.plan.area)),
                "destination layout changed"
            );
        } else {
            ensure!(
                self.ordinary_desktop_ready()
                    && self.display_fault.is_none()
                    && !self.display_targets.is_empty(),
                "workspace no longer available"
            );
        }
        let local = if over.attachment == anchor {
            stream.source_landing_point(over.mapping_id, over.point)?
        } else {
            stream.hit_point(over.mapping_id, over.point)?.1
        };
        let point = ScreenPoint {
            x: current
                .client
                .left
                .checked_add(local.x)
                .context("layout x overflow")?,
            y: current
                .client
                .top
                .checked_add(local.y)
                .context("layout y overflow")?,
        };
        Ok(Some((target, point)))
    }

    pub(in crate::runtime) fn forget_layout_connection(&mut self, connection: u64) {
        self.advance_input_scene("mapped window layout forgotten");
        self.viewport.layout_generations.remove(&connection);
        if self
            .viewport
            .layout_receipt
            .as_ref()
            .is_some_and(|r| r.connection == connection)
        {
            self.viewport.layout_receipt = None;
        }
        if self
            .viewport
            .pending_layout
            .as_ref()
            .is_some_and(|p| p.connection == connection)
        {
            self.viewport.pending_layout = None;
        }
        if let Some(t) = &self.viewport.layout
            && t.connection == connection
        {
            t.cancelled.store(true, Ordering::Release);
        }
    }

    fn layout_members(
        &self,
        connection: u64,
        anchor: u64,
        entries: &[Entry],
        workspace: Option<&anyremote_session::ViewerWorkspace>,
    ) -> Result<(Placement, Vec<Member>)> {
        let active = self.active.as_ref().context("layout anchor retired")?;
        let anchor_index = entries
            .iter()
            .position(|e| e.attachment == anchor)
            .context("missing anchor")?;
        let mut roots = Vec::new();
        let mut shapes = Vec::new();
        for e in entries {
            let id = self
                .state
                .attachment(connection, e.attachment)?
                .target
                .window_id()
                .context("layout requires APP views")?;
            let stream = if e.attachment == anchor {
                &active.view.window()?.stream
            } else {
                &self
                    .parallel
                    .parked
                    .get(&e.attachment)
                    .context("layout member is not attached")?
                    .stream
            };
            let (target, before) = stream.layout_root(e.mapping_id)?;
            let member = self
                .catalog
                .members
                .get(&id)
                .context("layout root left the authorized catalog")?;
            ensure!(
                member.role == WindowRole::Independent
                    && target.id() == member.target.id()
                    && target.id().value() == id,
                "layout root authority changed"
            );
            let work = WorkArea::for_window(&target)?;
            shapes.push((before.window, before.client));
            roots.push((target, before, work));
        }
        let area = roots[anchor_index].2;
        let needs_native_layout = roots
            .iter()
            .any(|(_, s, work)| *work != area || s.maximized);
        let placement = if workspace.is_some() {
            Placement::Twin
        } else if needs_native_layout {
            ensure!(
                self.ordinary_desktop_ready()
                    && self.display_fault.is_none()
                    && !self.display_targets.is_empty(),
                "observing separate work areas or maximized roots requires a drag workspace"
            );
            Placement::Observe
        } else {
            Placement::Arrange
        };
        let dpi = roots[anchor_index].1.dpi;
        // SAFETY: read the system drag threshold at the anchor's known DPI.
        let margin = [SM_CXDRAG, SM_CYDRAG].map(|axis| unsafe {
            windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(axis, dpi).max(1) as u32
        });
        // A managed viewport can own a different display for each mapped APP.
        // Moving its root onto the anchor display would invalidate that viewport.
        // Bind each presented root where it is; over=B still resolves in B's own frame.
        let outers = match placement {
            Placement::Arrange => {
                let work = roots.iter().fold(area.work, |acc, (_, before, _)| {
                    let fit = crate::native::fit_for_invisible_frame(before, area.work);
                    anyremote_windows_control::Rect {
                        left: acc.left.min(fit.left),
                        top: acc.top.min(fit.top),
                        right: acc.right.max(fit.right),
                        bottom: acc.bottom.max(fit.bottom),
                    }
                });
                geometry::project(entries, &shapes, anchor_index, work, margin)?
            }
            Placement::Observe => shapes.into_iter().map(|(outer, _)| outer).collect(),
            Placement::Twin => {
                let origin = workspace.expect("twin layout").anchor_origin;
                entries
                    .iter()
                    .zip(&shapes)
                    .map(|(entry, (outer, client))| {
                        let left = i64::from(origin[0])
                            + i64::from(entry.origin[0])
                            + i64::from(outer.left)
                            - i64::from(client.left);
                        let top = i64::from(origin[1])
                            + i64::from(entry.origin[1])
                            + i64::from(outer.top)
                            - i64::from(client.top);
                        Ok(anyremote_windows_control::Rect {
                            left: i32::try_from(left)?,
                            top: i32::try_from(top)?,
                            right: i32::try_from(left + i64::from(outer.width()))?,
                            bottom: i32::try_from(top + i64::from(outer.height()))?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            }
        };
        let members = roots
            .into_iter()
            .zip(outers)
            .zip(entries)
            .map(|(((target, before, work), outer), entry)| {
                let mut destination = None;
                if let Some(twin) = workspace
                    && outer != before.window
                {
                    let area = WorkArea::for_rect(outer)?;
                    if area != work {
                        let bounds = area.bounds;
                        let monitor = twin
                            .monitors
                            .iter()
                            .find(|m| {
                                m.bounds == [bounds.left, bounds.top, bounds.right, bounds.bottom]
                                    && m.work
                                        == [
                                            area.work.left,
                                            area.work.top,
                                            area.work.right,
                                            area.work.bottom,
                                        ]
                            })
                            .context("layout destination left the confirmed twin workspace")?;
                        destination =
                            Some((area, crate::remote_display::twin_effective_dpi(monitor.dpi)));
                    }
                }
                Ok(Member {
                    entry: *entry,
                    target,
                    destination,
                    plan: ResizePlan::translation(&before, work, outer)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((placement, members))
    }

    fn can_start_window_layout(&self) -> bool {
        let idle = self
            .active
            .as_ref()
            .and_then(ActiveAttachment::input_snapshot)
            .is_some_and(|s| s.buttons.is_empty() && s.keyboard.pressed.is_empty());
        idle && self.observed == self.tracker.revision()
            && !self.viewport.busy()
            && !self.viewport.parked_cleanup_pending()
            && self.activation.is_none()
            && self.view_selection_deadline().is_none()
            && self.held_move_deadline().is_none()
            && !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. })
            && batch::pointer_idle().is_ok()
    }

    pub(in crate::runtime) fn begin_display_window_layout(
        &mut self,
        connection: u64,
        request: RequestId,
        generation: u64,
        anchor: u64,
        entries: Vec<Entry>,
        workspace: Option<&anyremote_session::ViewerWorkspace>,
    ) -> Result<()> {
        self.require_selected(connection, anchor)?;
        ensure!(
            self.ordinary_desktop_ready(),
            "layout desktop authority expired"
        );
        ensure!(
            !matches!(self.state.snapshot().lease, LeaseState::Releasing { .. }),
            "session lease is releasing"
        );
        let last = self
            .viewport
            .layout_generations
            .get(&connection)
            .copied()
            .unwrap_or(0);
        ensure!(generation > last, "layout generation is stale");

        if !self.can_start_window_layout() {
            self.viewport
                .layout_generations
                .insert(connection, generation);
            if let Some(superseded) = self.viewport.pending_layout.replace(PendingLayout {
                connection,
                request,
                generation,
                anchor,
                entries,
                workspace: workspace.cloned(),
                deadline: Instant::now() + Duration::from_secs(3),
            }) {
                self.control_event(
                    superseded.connection,
                    ServerEvent::Error {
                        request_id: superseded.request,
                        attachment: Some(superseded.anchor),
                        error: Self::failure(
                            ErrorCode::Busy,
                            "superseded by a newer window layout",
                        ),
                    },
                );
            }
            return Ok(());
        }

        self.require_observed()?;
        self.viewport
            .layout_generations
            .insert(connection, generation);
        self.start_display_window_layout(
            connection, request, generation, anchor, &entries, workspace,
        )
    }

    fn start_display_window_layout(
        &mut self,
        connection: u64,
        request: RequestId,
        generation: u64,
        anchor: u64,
        entries: &[Entry],
        workspace: Option<&anyremote_session::ViewerWorkspace>,
    ) -> Result<()> {
        self.require_observed()?;
        self.require_selected(connection, anchor)?;
        ensure!(
            self.ordinary_desktop_ready(),
            "layout desktop authority expired"
        );
        batch::pointer_idle()?;
        self.advance_input_scene("mapped window layout started");
        self.viewport.layout_receipt = None;
        let translated_workspace = if let Some(workspace) = workspace {
            Some(self.confirm_workspace_displays(connection, workspace)?.0)
        } else {
            ensure!(
                self.viewport.twins.is_none(),
                "workspace coordinates are required"
            );
            None
        };
        let (placement, members) =
            self.layout_members(connection, anchor, entries, translated_workspace.as_ref())?;
        if placement == Placement::Observe {
            let windows = batch::readback(&members, anchor, placement)?;
            self.viewport.layout_receipt = Some(Receipt {
                connection,
                generation,
                members,
                placement,
            });
            self.advance_input_scene("mapped window layout observed");
            let workspace_origin = self.workspace_origin();
            self.control_event(
                connection,
                ServerEvent::MappedWindowLayout {
                    request_id: request,
                    generation,
                    anchor,
                    windows,
                    workspace_origin,
                },
            );
            return Ok(());
        }
        let permit = self.authority.mode_permit(false)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(3);
        let (sender, completion) = channel::sync_channel(1);
        let start = (|| -> Result<()> {
            for member in &members {
                self.viewport.prepare_layout_member(
                    anchor,
                    member,
                    self.thread_id,
                    &self.authority,
                    &cancelled,
                )?;
            }
            let worker_members = members.clone();
            let stop = cancelled.clone();
            let thread = self.thread_id;
            std::thread::Builder::new()
                .name("mapped-window-layout".into())
                .spawn(move || {
                    let mut entered = false;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        batch::apply(
                            &worker_members,
                            || {
                                permit.check()?;
                                batch::pointer_idle()?;
                                ensure!(
                                    !stop.load(Ordering::Acquire) && Instant::now() < deadline,
                                    "layout cancelled"
                                );
                                Ok(())
                            },
                            &mut entered,
                        )
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("layout worker unwound")));
                    let _ = sender.send((entered, result));
                    crate::native::wake_thread(thread, WAKE);
                })?;
            Ok(())
        })();
        if let Err(e) = start {
            self.viewport
                .finish_layout_members(anchor, &members, false)?;
            return Err(e);
        }
        self.viewport.layout = Some(Transaction {
            placement,
            connection,
            request,
            anchor,
            generation,
            members,
            cancelled,
            deadline: Some(deadline),
            completion,
        });
        Ok(())
    }

    pub(in crate::runtime) fn advance_window_layout(&mut self) -> bool {
        let mut finished = false;
        if let Some(t) = self.viewport.layout.as_mut() {
            let outcome = match t.completion.try_recv() {
                Ok(r) => Some(r),
                Err(channel::TryRecvError::Disconnected) => {
                    Some((false, Err(anyhow::anyhow!("layout worker ended"))))
                }
                Err(channel::TryRecvError::Empty) => {
                    if t.deadline.is_some_and(|d| Instant::now() >= d) {
                        t.cancelled.store(true, Ordering::Release);
                        t.deadline = None;
                        let (conn, id, anchor) = (t.connection, t.request, t.anchor);
                        self.control_event(
                            conn,
                            ServerEvent::Error {
                                request_id: id,
                                attachment: Some(anchor),
                                error: Self::failure(
                                    ErrorCode::Busy,
                                    "layout observation timed out",
                                ),
                            },
                        );
                    }
                    None
                }
            };
            if let Some((entered, result)) = outcome {
                let mut t = self.viewport.layout.take().unwrap();
                self.advance_input_scene("mapped window layout completed");
                let owned = self.viewport.finish_layout_members(
                    t.anchor,
                    &t.members,
                    entered && result.is_ok(),
                );
                finished = true;
                if t.deadline.is_some() && self.clients.contains_key(&t.connection) {
                    let measured = result.and(owned).and_then(|()| {
                        ensure!(
                            !t.cancelled.load(Ordering::Acquire) && self.ordinary_desktop_ready(),
                            "layout retired"
                        );
                        self.require_selected(t.connection, t.anchor)?;
                        for member in &t.members {
                            self.state
                                .attachment(t.connection, member.entry.attachment)?;
                        }
                        batch::readback(&t.members, t.anchor, t.placement)
                    });
                    let event = match measured {
                        Ok(windows) => {
                            self.viewport.layout_receipt = Some(Receipt {
                                connection: t.connection,
                                generation: t.generation,
                                members: std::mem::take(&mut t.members),
                                placement: t.placement,
                            });
                            let workspace_origin = self.workspace_origin();
                            ServerEvent::MappedWindowLayout {
                                request_id: t.request,
                                generation: t.generation,
                                anchor: t.anchor,
                                windows,
                                workspace_origin,
                            }
                        }
                        Err(e) => ServerEvent::Error {
                            request_id: t.request,
                            attachment: Some(t.anchor),
                            error: Self::failure(
                                control_error_code(&e),
                                format!("mapped window layout: {e:#}"),
                            ),
                        },
                    };
                    self.control_event(t.connection, event);
                }
            }
        }

        if self.viewport.layout.is_none()
            && let Some(pending) = self.viewport.pending_layout.as_ref()
        {
            if !self.clients.contains_key(&pending.connection) {
                self.viewport.pending_layout = None;
            } else if Instant::now() >= pending.deadline || !self.ordinary_desktop_ready() {
                let pending = self.viewport.pending_layout.take().unwrap();
                self.control_event(
                    pending.connection,
                    ServerEvent::Error {
                        request_id: pending.request,
                        attachment: Some(pending.anchor),
                        error: Self::failure(
                            ErrorCode::Busy,
                            "timed out waiting to arrange windows",
                        ),
                    },
                );
            } else if self.can_start_window_layout() {
                let pending = self.viewport.pending_layout.take().unwrap();
                if let Err(error) = self.start_display_window_layout(
                    pending.connection,
                    pending.request,
                    pending.generation,
                    pending.anchor,
                    &pending.entries,
                    pending.workspace.as_ref(),
                ) {
                    self.control_event(
                        pending.connection,
                        ServerEvent::Error {
                            request_id: pending.request,
                            attachment: Some(pending.anchor),
                            error: Self::failure(control_error_code(&error), error),
                        },
                    );
                }
            }
        }

        finished
    }
}
