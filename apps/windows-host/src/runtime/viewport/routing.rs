//! Source relocation and connector teardown on the runtime's desktop actor.
use super::*;
use crate::remote_display::{Path, PathLease};
use anyremote_windows_control::Rect;
use viewport_placement::PlacementGeometry;
use viewport_resize::Completion;

#[derive(Default)]
pub(super) struct Routing {
    lease: Option<PathLease>,
    movement: Option<Movement>,
    // Placement and scale are already settled. Rechecking them after removal
    // would try to sample a connector which Windows is actually retiring.
    cleaned: Option<RestoreStatus>,
}

impl Routing {
    pub(super) fn owns_connector(&self) -> bool {
        self.lease.is_some()
    }
}

struct Movement {
    original: WindowSnapshot,
    destination: Path,
    requested: Rect,
    phase: Phase,
}

enum Phase {
    Outbound,
    Observing(Option<PlacementGeometry>),
    Applied(PlacementGeometry),
    Returning,
    Returned,
    Unowned,
    Closed,
}

fn geometry(snapshot: &WindowSnapshot) -> PlacementGeometry {
    PlacementGeometry {
        window: snapshot.window,
        client: snapshot.client,
        dpi: snapshot.dpi,
    }
}

fn destination_rect(rect: Rect, from: Rect, to: Rect, work: Rect, maximized: bool) -> Result<Rect> {
    let anchor = [
        i64::from(to.left) + i64::from(rect.left) - i64::from(from.left),
        i64::from(to.top) + i64::from(rect.top) - i64::from(from.top),
    ];
    let extent = [i32::try_from(rect.width())?, i32::try_from(rect.height())?];
    // Routing preserves the natural extent, including for fixed-size windows.
    // Fit the origin now; a resizable root takes its new size after observing
    // the destination DPI. Windows owns the hidden borders on maximized roots.
    let [left, top] = if maximized {
        [i32::try_from(anchor[0])?, i32::try_from(anchor[1])?]
    } else {
        let fitted = native::fit_outer_rect(anchor, extent, work)?;
        [fitted.left, fitted.top]
    };
    Ok(Rect {
        left,
        top,
        right: left
            .checked_add(extent[0])
            .context("route exceeds screen coordinates")?,
        bottom: top
            .checked_add(extent[1])
            .context("route exceeds screen coordinates")?,
    })
}

impl Source {
    pub(super) fn settle_route_for_mode_cleanup(&mut self, authority: &Authority) -> Result<bool> {
        if let Some(lease) = &self.route.lease {
            lease.verify(authority, true)?;
        }
        self.finish_route_move(authority, true)
    }

    pub(super) fn check_mode_original_route(&self, authority: &Authority) -> Result<()> {
        if let Some(lease) = &self.route.lease {
            lease.check_source(authority)?;
        }
        Ok(())
    }

    pub(super) fn release_mode_route(&self, authority: &Authority) -> Result<()> {
        if let Some(lease) = &self.route.lease {
            lease.release(authority)?;
        }
        Ok(())
    }

    pub(super) fn prepare_route(
        &mut self,
        pool: &mut DisplayPool,
        authority: &Authority,
    ) -> Result<bool> {
        if self.display.is_some() {
            return Ok(true);
        }
        if self.route.lease.is_none() {
            self.route.lease = pool.reserve(authority, &self.target)?;
        }
        let Some(lease) = &self.route.lease else {
            return Ok(true);
        };
        let Some(path) = lease.prepare(authority)? else {
            return Ok(false);
        };
        if !path.same_connector(lease.source()) {
            if self.route.movement.is_none() {
                let current = self.target.snapshot()?;
                let area = native::WorkArea::for_display(&path.snapshot)?;
                let requested = destination_rect(
                    current.window,
                    lease.source().snapshot.bounds,
                    path.snapshot.bounds,
                    area.work,
                    current.maximized,
                )?;
                lease.check_window(authority, &self.target, lease.source(), false)?;
                lease.verify(authority, false)?;
                self.resize
                    .place(&self.target, &current, requested, Some(area))?;
                self.route.movement = Some(Movement {
                    original: current,
                    destination: path,
                    requested,
                    phase: Phase::Outbound,
                });
                return Ok(false);
            }
            if !self.finish_route_move(authority, false)? {
                return Ok(false);
            }
            ensure!(
                self.route
                    .movement
                    .as_ref()
                    .is_some_and(|m| matches!(m.phase, Phase::Applied(_))),
                "remote root did not adopt the leased monitor placement"
            );
        }
        let lease = self.route.lease.as_ref().expect("reserved route");
        lease.check_window(authority, &self.target, &path, false)?;
        self.display = Some(Controller::new(lease.clone(), &path));
        Ok(true)
    }

    /// Resolve completion before either rebasing the inner resize lease or
    /// retiring it. A native queue acknowledgement cannot substitute for the
    /// synchronous write returning and a fresh snapshot of the same root.
    fn finish_route_move(&mut self, authority: &Authority, cleanup: bool) -> Result<bool> {
        let Some(movement) = &mut self.route.movement else {
            return Ok(true);
        };
        if matches!(movement.phase, Phase::Outbound) {
            match self.resize.try_complete() {
                None => return Ok(false),
                Some(Completion::Finished(Ok(measured))) => {
                    movement.phase = Phase::Observing(measured)
                }
                Some(Completion::Cancelled) => movement.phase = Phase::Unowned,
                Some(Completion::Resized { .. }) => {
                    movement.phase = Phase::Unowned;
                    anyhow::bail!("unexpected resize completion during outbound placement");
                }
                Some(Completion::Finished(Err(error))) => {
                    movement.phase = Phase::Unowned;
                    return Err(error);
                }
            }
        }
        if let Phase::Observing(measured) = movement.phase {
            let actual = match self.target.snapshot() {
                Ok(value) => value,
                Err(anyremote_windows_control::Error::StaleTarget) => {
                    movement.phase = Phase::Closed;
                    return Ok(true);
                }
                Err(error) => return Err(error.into()),
            };
            let current = geometry(&actual);
            if actual.visible
                && !actual.minimized
                && actual.maximized == movement.original.maximized
                && (current.window.left, current.window.top)
                    == (movement.requested.left, movement.requested.top)
                && measured.is_none_or(|value| value == current)
            {
                let lease = self.route.lease.as_ref().expect("move owns its connector");
                lease.check_window(authority, &self.target, &movement.destination, cleanup)?;
                // A second read can race an external move; never adopt that
                // different geometry as the restoration baseline.
                let captured = PlacementLease::capture(&self.target)?;
                let mode = super::super::window_mode::native::inspect(&self.target)?;
                if geometry(&self.target.snapshot()?) != current {
                    anyhow::bail!(anyremote_windows_control::Error::StateChanged);
                }
                self.modes.record_owned(mode)?;
                self.placement = captured;
                movement.phase = Phase::Applied(current);
            } else {
                movement.phase = Phase::Unowned;
            }
        }
        Ok(true)
    }

    pub(super) fn restore_route(&mut self, authority: &Authority) -> Result<RestoreStatus> {
        let Some(lease) = self.route.lease.clone() else {
            return self.restore_placement(authority);
        };
        lease.verify(authority, true)?;
        let waiting = RestoreStatus::Pending(viewport_placement::PendingReason::NativeWrite);
        if !self.finish_route_move(authority, true)? {
            return Ok(waiting);
        }
        let outcome = if let Some(outcome) = self.route.cleaned {
            outcome
        } else {
            let outcome = self.restore_placement(authority)?;
            if matches!(outcome, RestoreStatus::Pending(_) | RestoreStatus::Ready) {
                return Ok(outcome);
            }
            self.route.cleaned = Some(outcome);
            outcome
        };
        if let Some(movement) = &mut self.route.movement {
            match movement.phase {
                Phase::Applied(applied)
                    if matches!(
                        outcome,
                        RestoreStatus::Restored | RestoreStatus::PreservedMaximized
                    ) =>
                {
                    let current = match self.target.snapshot() {
                        Ok(current) => Some(current),
                        Err(anyremote_windows_control::Error::StaleTarget) => None,
                        Err(error) => return Err(error.into()),
                    };
                    if let Some(current) = &current
                        && current.visible
                        && !current.minimized
                        && current.maximized == movement.original.maximized
                        && geometry(current) == applied
                    {
                        lease.check_window(authority, &self.target, &movement.destination, true)?;
                        lease.check_source(authority)?;
                        self.resize
                            .place(&self.target, current, movement.original.window, None)?;
                        movement.phase = Phase::Returning;
                        return Ok(waiting);
                    }
                    movement.phase = if current.is_none() {
                        Phase::Closed
                    } else {
                        Phase::Unowned
                    };
                }
                Phase::Returning => {
                    match self.resize.try_complete() {
                        None => return Ok(waiting),
                        Some(Completion::Finished(Ok(_))) => movement.phase = Phase::Returned,
                        Some(Completion::Resized { .. }) => {
                            movement.phase = Phase::Unowned;
                            anyhow::bail!("unexpected resize completion during return placement");
                        }
                        Some(Completion::Cancelled) => {
                            // Retirement already started before this cleanup
                            // write. A repeated revoke may still cancel its queue.
                            movement.phase = Phase::Unowned;
                        }
                        Some(Completion::Finished(Err(error))) => {
                            movement.phase = Phase::Unowned;
                            return Err(error);
                        }
                    }
                }
                _ => {}
            }
            if matches!(movement.phase, Phase::Returned) {
                match self.target.snapshot() {
                    Ok(actual)
                        if actual.window == movement.original.window
                            && actual.maximized == movement.original.maximized =>
                    {
                        lease.check_window(authority, &self.target, lease.source(), true)?;
                    }
                    Ok(_) => movement.phase = Phase::Unowned,
                    Err(anyremote_windows_control::Error::StaleTarget) => {
                        movement.phase = Phase::Closed
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        lease.release(authority)?;
        if self
            .route
            .movement
            .as_ref()
            .is_some_and(|m| matches!(m.phase, Phase::Closed))
        {
            return Ok(RestoreStatus::Closed);
        }
        if self
            .route
            .movement
            .as_ref()
            .is_some_and(|m| matches!(m.phase, Phase::Unowned))
        {
            return Ok(RestoreStatus::PreservedExternal);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn outbound_uses_destination_work_area_and_preserves_natural_extent() {
        let from = rect(0, 0, 1920, 1080);
        let to = rect(-1280, -100, 0, 924);
        let work = rect(-1240, -100, 0, 884);
        // Source offsets are relative to the monitor. A left taskbar and a
        // lower destination work-area edge both require a minimal translation.
        assert_eq!(
            destination_rect(rect(20, 800, 620, 1100), from, to, work, false).unwrap(),
            rect(-1240, 584, -640, 884)
        );
        assert_eq!(
            destination_rect(rect(200, 45, 800, 345), from, to, work, false).unwrap(),
            rect(-1080, -55, -480, 245)
        );
        assert_eq!(
            destination_rect(rect(600, 5, 2200, 305), from, to, work, false).unwrap(),
            rect(-1240, -95, 360, 205)
        );
        assert_eq!(
            destination_rect(rect(-8, -8, 1928, 1048), from, to, work, true).unwrap(),
            rect(-1288, -108, 648, 948)
        );
    }

    #[test]
    fn fit_before_narrowing_virtual_coordinates() {
        let from = rect(-2000, 0, 0, 1000);
        let to = rect(i32::MAX - 1024, 0, i32::MAX, 1000);
        let source = rect(-10, 10, 190, 110);
        assert_eq!(
            destination_rect(source, from, to, to, false).unwrap(),
            rect(i32::MAX - 200, 10, i32::MAX, 110)
        );
    }
}
