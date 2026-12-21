use super::*;

/// A physical move already submitted under the original foreground control's
/// mouse capture. Releasing with this receipt never repositions the pointer.
pub(super) struct Position {
    receiver: PointerOrigin,
    destination: TrackedWindow,
    point: ScreenPoint,
    epoch: u64,
}

fn visible_destination(target: &TrackedWindow, point: ScreenPoint) -> Result<bool, Error> {
    let _dpi = DpiScope::new()?;
    let current = target.snapshot()?;
    // SAFETY: value-only desktop hit test; a window found here never confers a grant.
    let hit = unsafe {
        WindowFromPoint(POINT {
            x: point.x,
            y: point.y,
        })
    };
    Ok(current.visible
        && current.enabled
        && !current.minimized
        && current.owner.is_none()
        && current.client.contains(point.x, point.y)
        && belongs(current.hwnd, hit))
}

impl InputController {
    pub(super) fn source_capture(&self, current: &WindowSnapshot) -> Result<Option<HWND>, Error> {
        let [(Button::Left, PointerTarget::Window(source, _))] = self.pointer_targets.as_slice()
        else {
            return Err(Error::StaleInput);
        };
        if source.id() != current.id || !self.only_left_owned() {
            return Err(Error::StaleTarget);
        }
        let source_gui = gui_info(current.thread_id)?;
        let foreground = gui_info(0)?;
        let receiver = source_gui.hwndCapture;
        let modal = GUI_INMOVESIZE | GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        // SAFETY: read the foreground, physical button and receiver thread.
        // None of these queries changes focus or sends a window message.
        let (front, held, thread) = unsafe {
            (
                GetForegroundWindow(),
                GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0,
                GetWindowThreadProcessId(receiver, None),
            )
        };
        let valid = current.foreground
            && front == current.hwnd
            && held
            && !receiver.0.is_null()
            && receiver == foreground.hwndCapture
            && thread == current.thread_id
            && belongs(current.hwnd, receiver)
            && ((source_gui.flags | foreground.flags) & modal).0 == 0
            && !self
                .system_drag
                .borrow()
                .as_ref()
                .is_some_and(system_drag::Drag::handed_off);
        Ok(valid.then_some(receiver))
    }

    /// Move the held left button to an exact physical pixel under ordinary
    /// capture in the originating root or its child. The caller resolves the
    /// destination within its own authorized layout. A missing or transferred
    /// capture returns `Ok(false)` without submitting a movement.
    pub fn try_move_captured_control(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        destination: &TrackedWindow,
        point: ScreenPoint,
    ) -> Result<bool, ControlError> {
        self.check_epoch(epoch)?;
        let result = (|| {
            let Some(current) = observed_move_geometry(self.pointer_geometry(geometry), true)?
            else {
                return Ok(false);
            };
            let pixel = POINT {
                x: point.x,
                y: point.y,
            };
            let input = absolute_motion(pixel)?;
            let previous = self.captured_control.take();
            let Some(receiver) = self.source_capture(&current)? else {
                return Ok(false);
            };
            let origin = match previous {
                Some(last)
                    if last.receiver.validate_hit()? == receiver
                        && last.receiver.window().id() == current.id =>
                {
                    last.receiver
                }
                Some(_) => return Ok(false),
                None => PointerOrigin::from_hit(
                    self.keyboard.backend().find(current.id)?.clone(),
                    receiver,
                )?,
            };
            let source_motion = self
                .system_drag
                .borrow()
                .as_ref()
                .and_then(|d| d.source_motion(&current, pixel, [receiver; 2]));
            if !visible_destination(destination, point)?
                || origin.capture()? != Some(receiver)
                || self.source_capture(&current)? != Some(receiver)
            {
                return Ok(false);
            }
            self.inject_pointer_motion(PreparedMotion {
                input,
                window: current.id,
                destination: MotionDestination {
                    point: pixel,
                    translation_revision: None,
                    system_receiver: false,
                    source_motion,
                },
            })?;
            self.captured_control = Some(Position {
                receiver: origin,
                destination: destination.clone(),
                point,
                epoch,
            });
            Ok(true)
        })();
        result.map_err(|error| self.fail(error))
    }

    /// Release at the last submitted pixel only while the same original control
    /// still captures the pointer. A changed capture or cursor returns `false`
    /// without injecting a button event. The caller retains cleanup ownership.
    pub fn try_release_captured_control(
        &mut self,
        epoch: u64,
        geometry: &WindowSnapshot,
        destination: &TrackedWindow,
        expected: ScreenPoint,
    ) -> Result<bool, ControlError> {
        self.check_epoch(epoch)?;
        let result = (|| {
            let Some(last) = &self.captured_control else {
                return Ok(false);
            };
            if last.epoch != epoch
                || last.receiver.window().id() != geometry.id
                || last.destination.id() != destination.id()
                || last.point != expected
            {
                return Err(Error::StaleInput);
            }
            let Some(current) = observed_move_geometry(self.pointer_geometry(geometry), true)?
            else {
                return Ok(false);
            };
            let _dpi = DpiScope::new()?;
            let mut point = POINT::default();
            // SAFETY: read the current physical cursor, without moving it.
            unsafe { GetCursorPos(&mut point) }
                .map_err(|e| Error::native("read captured control endpoint", e))?;
            if (point.x, point.y) != (last.point.x, last.point.y)
                || !visible_destination(&last.destination, expected)?
                || self.source_capture(&current)? != Some(last.receiver.validate_hit()?)
            {
                return Ok(false);
            }
            self.submit_button_up(Button::Left)?;
            Ok(true)
        })();
        result.map_err(|error| self.fail(error))
    }
}
