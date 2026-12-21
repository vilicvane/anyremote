//! Continue an existing window press across explicitly granted ordinary displays.
use super::*;
use crate::{DisplaySnapshot, Rect};

/// Physical outputs explicitly authorized for a window data drag on an exclusive
/// ordinary desktop. Bind before contact. The grant expires on a topology change.
/// This object neither acquires input ownership nor redirects keyboard input.
pub struct DragWorkspace {
    windows: Arc<crate::window::Shared>,
    outputs: Arc<[(TrackedDisplay, DisplaySnapshot)]>,
    landing: RefCell<Option<TrackedWindow>>,
}

/// A physical movement or release on the authorized workspace.
#[derive(Clone, Copy)]
pub enum WorkspaceDragInput {
    /// Submit a MOVE to this physical pixel.
    Move(ScreenPoint),
    /// Submit only LEFTUP at the final already reached pixel.
    Release(ScreenPoint),
}

impl DragWorkspace {
    /// Bind the operator-authorized outputs to their current topology and desktop.
    pub fn new(windows: &WindowTracker, outputs: &[TrackedDisplay]) -> Result<Self, Error> {
        let windows = windows.input_registry();
        windows.check()?;
        if outputs.is_empty() {
            return Err(Error::InvalidTarget("empty drag workspace"));
        }
        let mut bound = Vec::with_capacity(outputs.len());
        for output in outputs {
            if output.desktop() != &windows.input_desktop {
                return Err(Error::WrongDesktop);
            }
            bound.push((output.clone(), output.snapshot()?));
        }
        Ok(Self {
            windows,
            outputs: bound.into(),
            landing: RefCell::default(),
        })
    }

    /// Bind interruption of this accepted left press to the same exclusive outputs.
    /// If Windows later takes over its data drag, losing the client capture may
    /// request native Escape. The application determines the operation's result.
    pub fn bind_interruption(
        &self,
        owner: &mut InputController,
        epoch: u64,
        source: &WindowSnapshot,
    ) {
        if self.windows.input_desktop == owner.desktop
            && owner.only_left_owned()
            && let Some(drag) = owner.system_drag.get_mut().as_mut()
        {
            drag.bind_workspace(epoch, source, self.outputs.clone());
        }
    }

    /// Resolve a signed physical point. For a local gap beyond every granted
    /// monitor, project to the nearest reachable pixel. The caller receives
    /// the actual destination and must use it again on the final ordered UP.
    pub fn reachable_point(&self, requested: ScreenPoint) -> Result<ScreenPoint, Error> {
        let (output, snapshot, pixel) = self
            .outputs
            .iter()
            .map(|(output, snapshot)| {
                let pixel = closest(snapshot.bounds, requested);
                (output, snapshot, pixel)
            })
            .min_by_key(|(_, _, p)| distance(*p, requested))
            .ok_or(Error::OutsideTarget)?;
        if output.snapshot()? != *snapshot {
            return Err(Error::StaleGeometry);
        }
        Ok(pixel)
    }

    fn live_point(&self, point: ScreenPoint) -> Result<(), Error> {
        let (output, snapshot) = self
            .outputs
            .iter()
            .find(|(_, s)| s.bounds.contains(point.x, point.y))
            .ok_or(Error::OutsideTarget)?;
        if output.snapshot()? != *snapshot {
            return Err(Error::StaleGeometry);
        }
        Ok(())
    }

    fn target_at(
        &self,
        owner: &InputController,
        point: POINT,
        permits: &impl Fn(&TrackedWindow) -> bool,
    ) -> Result<TrackedWindow, Error> {
        // SAFETY: Read-only hit and process identity, scoped to physical pixels.
        let hit = unsafe { WindowFromPoint(point) };
        let root = owner
            .keyboard
            .backend()
            .workspace_target(&self.windows, hit)?;
        let mut hit_pid = 0;
        // SAFETY: Only the process ID of the observed HWND is written to local storage.
        unsafe { GetWindowThreadProcessId(hit, Some(&mut hit_pid)) };
        if hit_pid != root.snapshot()?.pid || !permits(&root) {
            return Err(Error::OutsideTarget);
        }
        owner.check_drag_hit(hit, &root, point)?;
        Ok(root)
    }

    /// Continue the controller's original held press with native source capture
    /// or its witnessed system handoff. Check both hits against the grant and
    /// the destination against an optional specific mapped root. UP requires
    /// the last submitted and actual cursor pixel. False means no input was
    /// sent. Disconnect and loss of authority still require normal cleanup.
    pub fn try_input(
        &self,
        owner: &mut InputController,
        epoch: u64,
        source: &WindowSnapshot,
        step: WorkspaceDragInput,
        mapped: Option<&TrackedWindow>,
        permits: impl Fn(&TrackedWindow) -> bool,
    ) -> Result<bool, ControlError> {
        let (release, point) = match step {
            WorkspaceDragInput::Move(p) => (false, p),
            WorkspaceDragInput::Release(p) => (true, p),
        };
        owner.check_epoch(epoch)?;
        let prewrite =
            (|| -> Result<Option<(WindowId, Option<MotionDestination>, TrackedWindow)>, Error> {
                let _dpi = DpiScope::new()?;
                if !owner.only_left_owned()
                    || self.windows.input_desktop != owner.desktop
                    || owner.target().id() != source.id
                {
                    return Err(Error::StaleInput);
                }
                let current = owner.pointer_geometry(source)?;
                let captures = || {
                    Ok::<_, Error>([
                        gui_info(current.thread_id)?.hwndCapture,
                        gui_info(0)?.hwndCapture,
                    ])
                };
                let before = captures()?;
                let pixel = POINT {
                    x: point.x,
                    y: point.y,
                };
                let cursor = owner.held_drag_cursor()?;
                let (system, motion) = {
                    let mut binding = owner.system_drag.borrow_mut();
                    let Some(drag) = binding.as_mut() else {
                        return Ok(None);
                    };
                    let system = match system_drag::capture_route_with_broker(
                        before,
                        || drag.detached_broker_capture(),
                        |h| Ok(belongs(current.hwnd, h)),
                    )? {
                        system_drag::CaptureRoute::System(receiver) => {
                            match drag.display_handoff(epoch, &current, receiver) {
                                Err(Error::CleanupPending | Error::StateChanged) => {
                                    return Ok(None);
                                }
                                proof => proof?,
                            }
                            true
                        }
                        system_drag::CaptureRoute::Scoped
                            if !drag.handed_off() && before[0] == before[1] =>
                        {
                            false
                        }
                        _ => return Ok(None),
                    };
                    if cursor != drag.last_point() || release && cursor != pixel {
                        return Err(Error::StaleGeometry);
                    }
                    (
                        system,
                        (!system)
                            .then(|| drag.source_motion(&current, pixel, before))
                            .flatten(),
                    )
                };
                if !system && owner.source_capture(&current)? != Some(before[0]) {
                    return Ok(None);
                }
                self.live_point(ScreenPoint {
                    x: cursor.x,
                    y: cursor.y,
                })?;
                self.live_point(point)?;
                let here = self.target_at(owner, cursor, &permits)?;
                let landing = if cursor == pixel {
                    here
                } else {
                    self.target_at(owner, pixel, &permits)?
                };
                if mapped.is_some_and(|w| w.id() != landing.id()) {
                    return Err(Error::OutsideTarget);
                }
                let broker_intact = !system
                    || before != [HWND::default(); 2]
                    || owner
                        .system_drag
                        .borrow()
                        .as_ref()
                        .and_then(system_drag::Drag::detached_broker_capture)
                        .is_some();
                if captures()? != before || !broker_intact {
                    // Capture transitioned before any input was written (for example,
                    // a browser tearing off or merging a tab); let the caller re-observe
                    // instead of cancelling the held press.
                    return Ok(None);
                }
                if owner.held_drag_cursor()? != cursor {
                    return Ok(None);
                }
                landing.validate()?;
                let destination = (!release).then_some(MotionDestination {
                    point: pixel,
                    translation_revision: None,
                    system_receiver: system,
                    source_motion: motion,
                });
                Ok(Some((current.id, destination, landing)))
            })();
        let (window, destination, landing) = match prewrite {
            Ok(Some(ready)) => ready,
            Ok(None) | Err(Error::StateChanged) => return Ok(false),
            Err(error) => return Err(owner.fail(error)),
        };
        let result = (|| -> Result<bool, Error> {
            let _dpi = DpiScope::new()?;
            self.landing.replace(Some(landing));
            if let Some(destination) = destination {
                owner.inject_pointer_motion(PreparedMotion {
                    input: absolute_motion(destination.point)?,
                    window,
                    destination,
                })?;
            } else {
                owner.submit_button_up(Button::Left)?;
            }
            Ok(true)
        })();
        result.map_err(|e| owner.fail(e))
    }
}

fn closest(rect: Rect, p: ScreenPoint) -> ScreenPoint {
    ScreenPoint {
        x: p.x.clamp(rect.left, rect.right - 1),
        y: p.y.clamp(rect.top, rect.bottom - 1),
    }
}

fn distance(a: ScreenPoint, b: ScreenPoint) -> i128 {
    (i128::from(a.x) - i128::from(b.x)).pow(2) + (i128::from(a.y) - i128::from(b.y)).pow(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_landing_selects_a_real_monitor_and_preserves_reachable_pixels() {
        let left = Rect {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 824,
        };
        let right = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let resolve = |x, y| {
            let p = ScreenPoint { x, y };
            [left, right]
                .map(|r| closest(r, p))
                .into_iter()
                .min_by_key(|q| distance(*q, p))
                .unwrap()
        };
        assert_eq!(resolve(-72, 42), ScreenPoint { x: -72, y: 42 });
        assert_eq!(resolve(-48, -500), ScreenPoint { x: -48, y: -200 });
        assert_eq!(resolve(25, -45), ScreenPoint { x: -1, y: -45 });
        assert_eq!(resolve(1950, 1079), ScreenPoint { x: 1919, y: 1079 });
        assert_eq!(
            resolve(i32::MIN, i32::MIN),
            ScreenPoint { x: -1280, y: -200 }
        );
    }
}
