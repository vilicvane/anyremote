//! Desktop routing through the existing coordinated input owner.
use super::*;
use crate::DisplaySnapshot;
mod data_drag;
use data_drag::DisplayPress;

/// Owned keyboard and pointer input for one monitor on the original ordinary desktop.
///
/// This uses the same keyboard receiver, button ownership, cleanup and desktop
/// quarantine as [`InputController`]. Only one of either controller may exist
/// per process/desktop. It never elevates, switches desktops, raises windows or
/// bypasses UIPI. Keep both trackers alive and pump display notifications.
///
/// Keyboard follows the current foreground within this desktop. Ordinary remote
/// APP focus changes do not change this desktop authorization. Pointer input
/// includes nonclient areas and the shell, but is confined to the selected
/// monitor's physical bounds. Viewer focus loss, disconnect and view replacement
/// require explicit cleanup and a fresh reset/acknowledgment.
///
/// An accepted DOWN retains its original UI thread for capture-only routing,
/// including OLE message-only capture. Cancellation requests do not authorize
/// mouse UP until capture ends; an uncooperative source remains quarantined.
/// This does not broaden window discovery or APP-scoped input permissions.
/// Keep every cancellation-sending thread alive and pumping messages until
/// `release_all` or `recover_pending` returns `Ok`, including recovery threads
/// and after controller Drop. Process exit cannot guarantee cleanup.
/// Retain the window tracker for event-driven cleanup wakes. If it was dropped,
/// retry cleanup after pumping messages; its event handle is no longer borrowable.
pub struct DesktopInputController {
    owner: InputController,
    display: TrackedDisplay,
    observe_data_drag: bool,
    press: Option<DisplayPress>,
}

enum PointerRoute {
    Window {
        target: TrackedWindow,
        hit: HWND,
        captured: bool,
    },
    Capture(PointerOrigin, capture::CaptureLease),
}

enum DownRoute {
    Hit,
    WindowCapture,
    OwnedCapture(capture::CaptureLease),
}

impl DesktopInputController {
    /// Claim the active unlocked Default desktop and bind a current display.
    /// `windows` must observe the same native desktop and remain alive.
    pub fn new(display: TrackedDisplay, windows: &WindowTracker) -> Result<Self, Error> {
        let owner = InputController::new_owner(NativeTarget::Desktop {
            display: display.clone(),
            windows: windows.input_registry(),
        })?;
        Ok(Self {
            owner,
            display,
            observe_data_drag: false,
            press: None,
        })
    }

    /// Enable system-mediated data drags on this explicitly granted monitor.
    /// Set this before the first click and supply a presented endpoint on release.
    /// Focus loss and disconnect must still use `release_all`.
    pub fn enable_data_drags(&mut self) {
        self.observe_data_drag = true;
    }

    /// The strong display identity used by this controller.
    pub fn display(&self) -> &TrackedDisplay {
        &self.display
    }

    /// Actual accepted key ownership, including incomplete cleanup.
    pub fn keyboard_state(&self) -> KeyboardState {
        self.owner.keyboard_state()
    }

    /// Whether this owner actually inserted an unmatched button DOWN.
    pub fn owns_button(&self, button: Button) -> bool {
        self.owner.owns_button(button)
    }

    /// Apply an ordered keyboard batch using the current foreground's layout.
    /// Return its sequence and actual state even after a failure. A new reset
    /// releases keyboard and pointer ownership before synchronization completes.
    /// Reset needs the original active desktop and live display, but no focused
    /// foreground window; a later real pointer click may establish that focus.
    /// Owned key UPs need only the original active desktop, so menu dismissal or
    /// foreground changes caused by their DOWN cannot strand synchronization.
    pub fn keyboard(
        &mut self,
        sequence: u64,
        events: &[KeyboardEvent],
    ) -> Result<KeyboardState, ControlError> {
        let _reset = matches!(events, [KeyboardEvent::KeyboardReset { .. }]).then(|| {
            ClickReset::new(
                self.owner.keyboard.backend().click_reset.clone(),
                ClickTarget::Desktop,
            )
        });
        let result = self.owner.keyboard(sequence, events);
        self.prune_scope();
        result
    }

    /// Start the user's real first click with a new reset and exactly one DOWN.
    /// This does not activate or raise the hit window. Its normal Windows mouse
    /// activation policy decides the result. Do not reset again after success;
    /// acknowledge the returned state and use the same epoch for its matching UP.
    pub fn begin_click(
        &mut self,
        sequence: u64,
        epoch: u64,
        geometry: &DisplaySnapshot,
        point: ScreenPoint,
        button: Button,
    ) -> Result<KeyboardState, ControlError> {
        // Receiver checks stale sequence/epoch before new validation or cleanup.
        // Reset itself needs no foreground APP: this click may establish it.
        self.keyboard(sequence, &[KeyboardEvent::KeyboardReset { epoch }])?;
        let prepared = (|| {
            // Reset released our own keys. Reject all remaining physical keys,
            // not only modifiers, before beginning somebody else's gesture.
            for code in 8..=254 {
                // SAFETY: Fixed native VK range, read-only physical-state query.
                if unsafe { GetAsyncKeyState(code) } < 0 {
                    return Err(Error::ForeignInput(code as u16));
                }
            }
            self.geometry(geometry, point)?;
            Ok(())
        })();
        if let Err(error) = prepared {
            return Err(self.owner.fail(error));
        }
        self.button(epoch, geometry, point, button, true)?;
        Ok(self.keyboard_state())
    }

    /// Move to a physical screen coordinate in the presented monitor snapshot.
    /// Desktop mode authorizes the whole active monitor on the unlocked Default
    /// desktop, matching `hover_desktop_pointer` and `pointer_frame`.
    pub fn move_pointer(
        &mut self,
        epoch: u64,
        geometry: &DisplaySnapshot,
        point: ScreenPoint,
    ) -> Result<(), ControlError> {
        self.owner.check_epoch(epoch)?;
        let result = (|| {
            let current = self.geometry(geometry, point)?;
            self.check_foreign_buttons()?;
            let preparation = match self
                .press
                .as_mut()
                .map(|press| press.motion(&self.owner, epoch, &current, point))
            {
                Some(Ok(prep)) => Some(prep),
                Some(Err(error @ (Error::WrongDesktop | Error::ForeignInput(_)))) => {
                    return Err(error);
                }
                Some(Err(_)) | None => None,
            };
            inject_mouse(motion(&current, point)?)?;
            if let (Some(press), Some(preparation)) = (&mut self.press, preparation) {
                press.submitted(point, preparation);
            }
            Ok(())
        })();
        self.finish(result)
    }

    /// Insert a positioned DOWN or release this owner's accepted button.
    /// Ordinary UP only needs the current epoch and original active desktop.
    /// With data drags enabled, UP for a system drag must name the presented
    /// endpoint. Use `release_all` to cancel a gesture during view replacement.
    pub fn button(
        &mut self,
        epoch: u64,
        geometry: &DisplaySnapshot,
        point: ScreenPoint,
        button: Button,
        down: bool,
    ) -> Result<(), ControlError> {
        if !down {
            return self
                .release_button_with_endpoint(epoch, button, || Some((geometry.clone(), point)));
        }
        self.owner.check_epoch(epoch)?;
        let result = (|| {
            let newly_owned = down && !self.owner.buttons.contains(button);
            let prepared = if newly_owned {
                let current = self.geometry(geometry, point)?;
                self.check_foreign_buttons()?;
                // Best-effort origin observation for OLE data drags and
                // WM_CANCELMODE cleanup on ordinary windows. Protected Shell
                // surfaces (Windows 11 Toast notifications, Action Center,
                // Start Menu) and elevated/UIPI-protected apps (e.g. QQ Music,
                // Task Manager) deny GetThreadDesktop/SetPropW to non-elevated
                // UIAccess hosts, while SendInput still delivers cleanly.
                let observed = self.try_observe_down_origin(point);
                Some((motion(&current, point)?, observed))
            } else {
                None
            };
            let mut press = match &prepared {
                Some((_, Some((origin, DownRoute::Hit))))
                    if self.observe_data_drag
                        && button == Button::Left
                        && self.owner.buttons.is_empty() =>
                {
                    DisplayPress::arm(origin, epoch, geometry, point, &self.owner.desktop)
                }
                _ => None,
            };
            self.owner.buttons.set(
                button,
                down,
                &mut NativeButtons {
                    desktop: &self.owner.desktop,
                    motion: prepared.as_ref().map(|(motion, _)| *motion),
                },
            )?;
            if let Some((_, observed)) = prepared {
                if let Some(press) = &mut press {
                    press.committed();
                }
                self.press = press;
                if let Some((target, _)) = observed {
                    self.owner
                        .pointer_targets
                        .push((button, PointerTarget::Desktop(target)));
                }
            } else if !self.owner.buttons.contains(button) {
                self.owner
                    .pointer_targets
                    .retain(|(owned, _)| *owned != button);
            }
            Ok(())
        })();
        self.finish(result)
    }

    /// Release an owned button. An ordinary release tolerates a retired frame.
    /// A system data drag requires a live endpoint at the last submitted pixel.
    pub fn release_button_with_endpoint(
        &mut self,
        epoch: u64,
        button: Button,
        endpoint: impl FnOnce() -> Option<(DisplaySnapshot, ScreenPoint)>,
    ) -> Result<(), ControlError> {
        self.owner.check_epoch(epoch)?;
        let result = (|| {
            if button == Button::Left
                && self.owner.buttons.contains(button)
                && self.observe_data_drag
            {
                if let Some(press) = &mut self.press {
                    press.release(&self.owner, &self.display, epoch, endpoint)?;
                } else {
                    for (_, target) in &self.owner.pointer_targets {
                        if let PointerTarget::Desktop(origin) = target {
                            let _ = origin.capture();
                        }
                    }
                }
            }
            self.owner.submit_button_up(button)
        })();
        self.finish(result)
    }

    /// Position the pointer and send signed raw wheel units in the same record.
    /// A Windows wheel detent is 120 units; horizontal units retain their sign.
    pub fn wheel(
        &mut self,
        epoch: u64,
        geometry: &DisplaySnapshot,
        point: ScreenPoint,
        delta: i16,
        horizontal: bool,
    ) -> Result<(), ControlError> {
        self.owner.check_epoch(epoch)?;
        let result = (|| {
            let current = self.geometry(geometry, point)?;
            self.check_foreign_buttons()?;
            let motion = motion(&current, point)?;
            inject_mouse(MOUSEINPUT {
                mouseData: i32::from(delta) as u32,
                dwFlags: motion.dwFlags
                    | if horizontal {
                        MOUSEEVENTF_HWHEEL
                    } else {
                        MOUSEEVENTF_WHEEL
                    },
                ..motion
            })
        })();
        self.finish(result)
    }

    /// Establish a fresh input epoch and inject the opening touch or pen frame
    /// bounded to the granted monitor snapshot.
    pub fn begin_pointer(
        &mut self,
        sequence: u64,
        epoch: u64,
        geometry: &DisplaySnapshot,
        device: SyntheticPointerDevice,
        contacts: &[PointerContactInput],
    ) -> Result<KeyboardState, ControlError> {
        self.keyboard(sequence, &[KeyboardEvent::KeyboardReset { epoch }])?;
        self.pointer_frame(epoch, geometry, device, contacts)?;
        Ok(self.keyboard_state())
    }

    /// Inject an atomic multi-touch (`PT_TOUCH`) or stylus/pen (`PT_PEN`) frame
    /// bounded to the granted monitor snapshot.
    pub fn pointer_frame(
        &mut self,
        epoch: u64,
        geometry: &DisplaySnapshot,
        device: SyntheticPointerDevice,
        contacts: &[PointerContactInput],
    ) -> Result<(), ControlError> {
        self.owner.check_epoch(epoch)?;
        let result = (|| {
            self.owner.desktop.ensure_active()?;
            let current = self.display.snapshot()?;
            if geometry != &current {
                return Err(Error::StaleGeometry);
            }
            for contact in contacts {
                if !matches!(
                    contact.phase,
                    PointerContactPhase::Up | PointerContactPhase::Cancel
                ) && !current.bounds.contains(contact.screen.x, contact.screen.y)
                {
                    return Err(Error::OutsideTarget);
                }
            }
            self.owner.synthetic_pointers.inject(device, contacts)
        })();
        self.finish(result)
    }

    /// Invalidate synchronization and cancel/release every accepted key/button.
    /// This deliberately does not require a live display or foreground window.
    /// Failed releases remain owned for retry on the original active desktop.
    pub fn release_all(&mut self) -> Result<(), CleanupError> {
        self.press = None;
        let result = self.owner.release_all();
        self.prune_scope();
        result
    }

    /// Retry the same process-wide quarantine used by window controllers.
    pub fn recover_pending() -> Result<(), CleanupError> {
        InputController::recover_pending()
    }

    fn geometry(
        &self,
        supplied: &DisplaySnapshot,
        point: ScreenPoint,
    ) -> Result<DisplaySnapshot, Error> {
        self.owner.desktop.ensure_active()?;
        let current = self.display.snapshot()?;
        validate_geometry(supplied, &current, point)?;
        Ok(current)
    }

    fn check_foreign_buttons(&self) -> Result<(), Error> {
        for button in Button::ALL {
            if !self.owner.buttons.contains(button)
                // SAFETY: Fixed physical button key; actual owned buttons are exempt.
                && unsafe { GetAsyncKeyState(i32::from(button.virtual_key())) } < 0
            {
                return Err(Error::ForeignInput(button.virtual_key()));
            }
        }
        Ok(())
    }

    fn try_observe_down_origin(&self, point: ScreenPoint) -> Option<(PointerOrigin, DownRoute)> {
        let target = self.pointer_target(point).ok()?;
        let (origin, route) = match target {
            PointerRoute::Window {
                target,
                hit,
                captured,
            } => {
                self.remember(&target).ok()?;
                let origin = self
                    .owner
                    .gesture
                    .borrow_mut()
                    .origin(target, hit, self.owner.scope.borrow().len())
                    .ok()?;
                (
                    origin,
                    if captured {
                        DownRoute::WindowCapture
                    } else {
                        DownRoute::Hit
                    },
                )
            }
            PointerRoute::Capture(origin, capture) => (origin, DownRoute::OwnedCapture(capture)),
        };
        match &route {
            DownRoute::OwnedCapture(capture) => {
                if !capture.validate_current().ok()? {
                    return None;
                }
                let foreground_capture = gui_info(0).ok()?.hwndCapture;
                if !foreground_capture.0.is_null() && foreground_capture != capture.hwnd() {
                    return None;
                }
            }
            DownRoute::WindowCapture => {
                let hit = origin.validate_hit().ok()?;
                if gui_info(0).ok()?.hwndCapture != hit || origin.capture().ok()? != Some(hit) {
                    return None;
                }
            }
            DownRoute::Hit => {
                let hit = origin.validate_hit().ok()?;
                let _dpi = DpiScope::new().ok()?;
                if !gui_info(0).ok()?.hwndCapture.0.is_null()
                    || origin.capture().ok()?.is_some()
                    // SAFETY: Read-only physical hit test under scoped DPI.
                    || unsafe { WindowFromPoint(POINT { x: point.x, y: point.y }) } != hit
                {
                    return None;
                }
            }
        }
        Some((origin, route))
    }

    fn pointer_target(&self, point: ScreenPoint) -> Result<PointerRoute, Error> {
        let _dpi = DpiScope::new()?;
        self.check_foreign_buttons()?;
        let mut capture = gui_info(0)?.hwndCapture;
        let mut captured_origin = None;
        for (_, origin) in &self.owner.pointer_targets {
            let PointerTarget::Desktop(origin) = origin else {
                unreachable!("desktop wrapper retains desktop pointer origins")
            };
            if let Some(observed) = origin.capture()? {
                if !capture.0.is_null() && capture != observed {
                    return Err(Error::OutsideTarget);
                }
                capture = observed;
                captured_origin = Some(origin);
            }
        }
        if let Some(origin) = captured_origin {
            let lease = self.owner.gesture.borrow_mut().capture(
                origin,
                capture,
                self.owner.scope.borrow().len(),
            )?;
            self.owner.desktop.ensure_active()?;
            self.owner
                .keyboard
                .backend()
                .check_foreign_modifiers(lease.thread_id(), &self.keyboard_state().pressed)?;
            if !lease.validate_current()? {
                return Err(Error::StateChanged);
            }
            return Ok(PointerRoute::Capture(origin.clone(), lease));
        }
        // Menus and dropdowns can retain capture after every button is up.
        // The desktop grant permits them; physical button conflicts were
        // rejected above, and the capture owner is validated below.
        let hit = if capture.0.is_null() {
            // SAFETY: Physical coordinates under scoped per-monitor awareness.
            unsafe {
                WindowFromPoint(POINT {
                    x: point.x,
                    y: point.y,
                })
            }
        } else {
            capture
        };
        let target = self.owner.keyboard.backend().desktop_target(hit)?;
        let snapshot = target.snapshot()?;
        let target_capture = gui_info(snapshot.thread_id)?.hwndCapture;
        if !target_capture.0.is_null() && target_capture != capture {
            return Err(Error::OutsideTarget);
        }
        if !capture.0.is_null() {
            // Windows can route a gesture to a hidden capture window. The
            // strong target and active desktop were checked above; require
            // capture to remain current instead of requiring a visible APP.
            if target_capture != capture {
                return Err(Error::OutsideTarget);
            }
            self.owner.desktop.ensure_active()?;
            self.owner
                .keyboard
                .backend()
                .check_foreign_modifiers(snapshot.thread_id, &self.keyboard_state().pressed)?;
            self.remember(&target)?;
        } else {
            self.owner
                .keyboard
                .backend()
                .eligible_target(&snapshot, &self.keyboard_state().pressed)?;
        }
        Ok(PointerRoute::Window {
            target,
            hit,
            captured: !capture.0.is_null(),
        })
    }

    fn remember(&self, target: &TrackedWindow) -> Result<(), Error> {
        let mut scope = self.owner.scope.borrow_mut();
        if !scope.iter().any(|old| old.id() == target.id()) {
            self.owner.gesture.borrow().reserve_identity(scope.len())?;
            scope.push(target.clone());
        }
        Ok(())
    }

    fn prune_scope(&mut self) {
        if !self.owner.only_left_owned() || !self.keyboard_state().synchronized {
            self.press = None;
        }
        if self.owner.buttons.is_empty() {
            self.owner.scope.borrow_mut().clear();
            *self.owner.gesture.borrow_mut() = DesktopGesture::default();
        }
    }

    fn finish(&mut self, result: Result<(), Error>) -> Result<(), ControlError> {
        let idle = self.owner.buttons.is_empty() && self.keyboard_state().pressed.is_empty();
        let result = result.map_err(|error| {
            // Preserve keyboard synchronization on harmless pre-mutation
            // rejections when no buttons or keys are held (e.g. a transient
            // StaleGeometry frame during display refresh).
            if idle
                && matches!(
                    error,
                    Error::StaleGeometry
                        | Error::OutsideTarget
                        | Error::StateChanged
                        | Error::NotForeground
                )
            {
                ControlError {
                    cause: ControlFailure::Native(error),
                    cleanup: None,
                }
            } else {
                self.owner.fail(error)
            }
        });
        self.prune_scope();
        result
    }
}

fn validate_geometry(
    supplied: &DisplaySnapshot,
    current: &DisplaySnapshot,
    point: ScreenPoint,
) -> Result<(), Error> {
    if supplied != current {
        return Err(Error::StaleGeometry);
    }
    if !current.bounds.contains(point.x, point.y) {
        return Err(Error::OutsideTarget);
    }
    Ok(())
}

fn motion(current: &DisplaySnapshot, point: ScreenPoint) -> Result<MOUSEINPUT, Error> {
    let bounds = current.virtual_bounds;
    let width = i32::try_from(bounds.width()).map_err(|_| Error::OutsideTarget)?;
    let height = i32::try_from(bounds.height()).map_err(|_| Error::OutsideTarget)?;
    Ok(MOUSEINPUT {
        dx: normalize(point.x, bounds.left, width)?,
        dy: normalize(point.y, bounds.top, height)?,
        dwFlags: MOUSEEVENTF_MOVE
            | MOUSEEVENTF_ABSOLUTE
            | MOUSEEVENTF_VIRTUALDESK
            | MOUSEEVENTF_MOVE_NOCOALESCE,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests;
