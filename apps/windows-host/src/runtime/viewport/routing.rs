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

fn translated(rect: Rect, from: Rect, to: Rect) -> Result<Rect> {
    let dx = i64::from(to.left) - i64::from(from.left);
    let dy = i64::from(to.top) - i64::from(from.top);
    Ok(Rect {
        left: i32::try_from(i64::from(rect.left) + dx)?,
        top: i32::try_from(i64::from(rect.top) + dy)?,
        right: i32::try_from(i64::from(rect.right) + dx)?,
        bottom: i32::try_from(i64::from(rect.bottom) + dy)?,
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
                let requested = translated(
                    current.window,
                    lease.source().snapshot.bounds,
                    path.snapshot.bounds,
                )?;
                lease.check_window(authority, &self.target, lease.source(), false)?;
                lease.verify(authority, false)?;
                self.resize.place(&self.target, &current, requested)?;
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
                            .place(&self.target, current, movement.original.window)?;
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
