//! One press on a presented display. The system receiver is only a route for
//! that press. The window under each physical point is checked independently.
use super::*;

pub(super) struct DisplayPress {
    origin: PointerOrigin,
    display: DisplaySnapshot,
    drag: system_drag::Drag,
    // Keep the checked window under the destination pixel alive through the
    // native write. A desktop grant can span changes in the window at a pixel.
    landing: TrackedWindow,
    _interest: Option<system_drag::interest::Lease>,
}

pub(super) struct Prepared {
    pub(super) system: bool,
    source_motion: Option<system_drag::CapturedMotion>,
}

impl DisplayPress {
    pub(super) fn arm(
        origin: &PointerOrigin,
        epoch: u64,
        display: &DisplaySnapshot,
        point: ScreenPoint,
        desktop: &Desktop,
    ) -> Option<Self> {
        let root = origin.window();
        // `system_drag::Drag::scope` requires the top-level root and click hit
        // to share one UI thread. Cross-thread embedded children (such as
        // out-of-process WebView2 inside a Tauri window) use `AttachThreadInput`
        // queues where a same-thread `Drag` can never validate and would falsely
        // reject normal clicks as `StaleInput` on button release.
        if root
            .snapshot()
            .ok()
            .is_none_or(|snap| snap.thread_id != origin.thread_id())
        {
            return None;
        }
        let interest = root.observe_drag_actions(desktop);
        let drag = system_drag::Drag::arm(
            root.clone(),
            origin.thread_id(),
            epoch,
            native(point),
            false,
        )?;
        Some(Self {
            origin: origin.clone(),
            display: display.clone(),
            drag,
            landing: root.clone(),
            _interest: interest,
        })
    }

    pub(super) fn committed(&mut self) {
        self.drag.committed();
    }

    fn receiver(&self) -> Result<Option<HWND>, Error> {
        // An ordinary capture on the original thread keeps its existing route.
        // CleanupPending here means a second observation found a different owner.
        match self.origin.capture() {
            Ok(source) if !self.drag.handed_off() => {
                let foreground = gui_info(0)?.hwndCapture;
                if !foreground.0.is_null() && source != Some(foreground) {
                    return Err(Error::OutsideTarget);
                }
                Ok(None)
            }
            Ok(_) => Err(Error::OutsideTarget),
            Err(Error::CleanupPending) => {
                let handle = gui_info(self.origin.thread_id())?.hwndCapture;
                if handle.0.is_null() || gui_info(0)?.hwndCapture != handle {
                    return Err(Error::OutsideTarget);
                }
                // An attached child or owned popup belonging to the exact same
                // authorized root (e.g. WebView2's `Chrome_RenderWidgetHostHWND`
                // inside Tauri) holds ordinary UI capture, not an external OLE
                // drag receiver (`DataExchangeHost` / `CLIPBRDWNDCLASS`).
                let root = self.origin.window().hwnd();
                if !self.drag.handed_off()
                    && (belongs(root, handle)
                        // SAFETY: read-only root-owner query on the observed capture HWND.
                        || unsafe { GetAncestor(handle, GA_ROOTOWNER) == root })
                {
                    return Ok(None);
                }
                Ok(Some(handle))
            }
            Err(err) => Err(err),
        }
    }

    pub(super) fn motion(
        &mut self,
        owner: &InputController,
        epoch: u64,
        display: &DisplaySnapshot,
        point: ScreenPoint,
    ) -> Result<Prepared, Error> {
        if let Some(receiver) = self.receiver()? {
            self.validate(owner, epoch, receiver, display, point, false)?;
            return Ok(Prepared {
                system: true,
                source_motion: None,
            });
        }
        let source_motion = self.origin.window().snapshot().ok().and_then(|current| {
            let captures = [
                gui_info(self.origin.thread_id()).ok()?.hwndCapture,
                gui_info(0).ok()?.hwndCapture,
            ];
            self.drag.source_motion(&current, native(point), captures)
        });
        Ok(Prepared {
            system: false,
            source_motion,
        })
    }

    pub(super) fn submitted(&mut self, point: ScreenPoint, preparation: Prepared) {
        self.drag.moved(
            self.origin.window().id(),
            native(point),
            preparation.system,
            preparation.source_motion,
        );
    }

    pub(super) fn release(
        &mut self,
        owner: &InputController,
        display: &TrackedDisplay,
        epoch: u64,
        endpoint: impl FnOnce() -> Option<(DisplaySnapshot, ScreenPoint)>,
    ) -> Result<(), Error> {
        if let Some(receiver) = self.receiver()? {
            let (presented, point) = endpoint().ok_or(Error::StaleGeometry)?;
            validate_geometry(&presented, &display.snapshot()?, point)?;
            self.validate(owner, epoch, receiver, &presented, point, true)?;
        }
        Ok(())
    }

    fn validate(
        &mut self,
        owner: &InputController,
        epoch: u64,
        receiver: HWND,
        display: &DisplaySnapshot,
        destination: ScreenPoint,
        release: bool,
    ) -> Result<(), Error> {
        let _dpi = DpiScope::new()?;
        let current = self.origin.window().snapshot()?;
        if !owner.only_left_owned() || self.display != *display {
            return Err(Error::StaleInput);
        }
        self.drag.display_handoff(epoch, &current, receiver)?;
        let cursor = owner.held_drag_cursor()?;
        let landing = current_landing(
            display,
            self.drag.last_point(),
            cursor,
            destination,
            release,
            |p| target_at(owner, p),
        )?;
        self.origin.validate_hit()?;
        if gui_info(self.origin.thread_id())?.hwndCapture != receiver
            || gui_info(0)?.hwndCapture != receiver
        {
            return Err(Error::StateChanged);
        }
        self.landing = landing;
        self.landing.validate()
    }
}

fn native(p: ScreenPoint) -> POINT {
    POINT { x: p.x, y: p.y }
}

/// Resolve the actual eligible windows for this sample on the granted monitor.
/// An application can dismiss a popup between two inputs at the same pixel.
fn current_landing<T>(
    display: &DisplaySnapshot,
    last: POINT,
    cursor: POINT,
    destination: ScreenPoint,
    release: bool,
    mut resolve: impl FnMut(POINT) -> Result<T, Error>,
) -> Result<T, Error> {
    validate_points(display, last, cursor, destination, release)?;
    let current = resolve(cursor)?;
    if cursor == native(destination) {
        Ok(current)
    } else {
        resolve(native(destination))
    }
}

fn validate_points(
    display: &DisplaySnapshot,
    last: POINT,
    cursor: POINT,
    destination: ScreenPoint,
    release: bool,
) -> Result<(), Error> {
    if cursor != last
        || !display.bounds.contains(cursor.x, cursor.y)
        || !display.bounds.contains(destination.x, destination.y)
        || (release && last != native(destination))
    {
        return Err(Error::OutsideTarget);
    }
    Ok(())
}

fn target_at(owner: &InputController, point: POINT) -> Result<TrackedWindow, Error> {
    // SAFETY: Ordinary read-only hit test of a point on the authorized display.
    let hit = unsafe { WindowFromPoint(point) };
    let root = owner.keyboard.backend().desktop_target(hit)?;
    owner.check_drag_hit(hit, &root, point)?;
    Ok(root)
}

impl InputController {
    pub(in crate::input) fn held_drag_cursor(&self) -> Result<POINT, Error> {
        self.desktop.ensure_active()?;
        for button in Button::ALL {
            // SAFETY: Only fixed physical button states are queried.
            if (unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0)
                != (button == Button::Left)
            {
                return Err(Error::ForeignInput(button.virtual_key()));
            }
        }
        let mut cursor = POINT::default();
        // SAFETY: Caller has selected physical coordinates for this thread.
        unsafe { GetCursorPos(&mut cursor) }
            .map_err(|e| Error::native("read desktop drag position", e))?;
        Ok(cursor)
    }

    pub(in crate::input) fn check_drag_hit(
        &self,
        hit: HWND,
        root: &TrackedWindow,
        point: POINT,
    ) -> Result<(), Error> {
        self.keyboard
            .backend()
            .eligible_target(&root.snapshot()?, &self.keyboard_state().pressed)?;
        // SAFETY: Verify the visible target after retaining its root.
        if unsafe { WindowFromPoint(point) } != hit {
            return Err(Error::StateChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dismissing_a_popup_preserves_desktop_motion_and_a_stationary_physical_release() {
        let display = crate::display::test_snapshot();
        let cursor = POINT { x: -120, y: 120 };
        let here = ScreenPoint {
            x: cursor.x,
            y: cursor.y,
        };
        let next = ScreenPoint { x: -100, y: 120 };
        let mut visible = "popup";
        assert_eq!(
            current_landing(&display, cursor, cursor, here, false, |_| Ok(visible)).unwrap(),
            "popup"
        );
        visible = "editor";
        let mut observations = Vec::new();
        let after = current_landing(&display, cursor, cursor, next, false, |p| {
            observations.push(p);
            Ok(if p == cursor { visible } else { "document" })
        })
        .unwrap();
        assert_eq!(observations, [cursor, native(next)]);
        assert_eq!(after, "document");
        // No further motion is needed when the real UP occurs over the editor.
        assert_eq!(
            current_landing(&display, cursor, cursor, here, true, |_| Ok(visible)).unwrap(),
            "editor"
        );
        for (endpoint, release) in [(next, false), (here, true)] {
            assert!(
                current_landing(&display, cursor, cursor, endpoint, release, |_| {
                    Err::<(), _>(Error::OutsideTarget)
                })
                .is_err()
            );
        }
        let denied = current_landing(&display, cursor, cursor, next, false, |p| {
            if p == cursor {
                Ok(visible)
            } else {
                Err(Error::OutsideTarget)
            }
        });
        assert!(matches!(denied, Err(Error::OutsideTarget)));
        assert!(
            current_landing(
                &display,
                cursor,
                cursor,
                next,
                true,
                |_| -> Result<(), Error> { panic!("a release cannot move the remote cursor") }
            )
            .is_err()
        );
    }

    #[test]
    fn desktop_data_drag_needs_a_submitted_pixel_on_the_bound_display_to_release() {
        let display = crate::display::test_snapshot();
        let start = POINT { x: -900, y: 120 };
        let outside_window = ScreenPoint { x: -75, y: 130 };
        assert!(validate_points(&display, start, start, outside_window, false).is_ok());
        assert!(validate_points(&display, start, start, outside_window, true).is_err());
        let final_pixel = native(outside_window);
        assert!(validate_points(&display, final_pixel, final_pixel, outside_window, true).is_ok());
        assert!(validate_points(&display, final_pixel, start, outside_window, true).is_err());
        let next_screen = ScreenPoint { x: 0, y: 130 };
        assert!(validate_points(&display, start, start, next_screen, false).is_err());
    }
}
