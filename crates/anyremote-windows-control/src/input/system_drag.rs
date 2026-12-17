//! A witnessed handoff of one accepted left press to the Windows drag receiver.
//! No external HWND is tracked, marked, messaged or granted standalone input.
use super::*;

pub(crate) mod interest;
mod receiver;
mod transfer;
pub(super) use transfer::Motion as CapturedMotion;
mod visual;
pub use visual::DragVisual;
pub(crate) mod witness;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Ready,
    MotionOnly,
    AwaitingEvidence,
}

impl Route {
    pub(super) fn require_up(self) -> Result<(), Error> {
        match self {
            Self::Ready => Ok(()),
            Self::MotionOnly | Self::AwaitingEvidence => Err(Error::CleanupPending),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureRoute {
    None,
    Scoped,
    System(HWND),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiverPosition {
    BeforeMove,
    Submitted,
    Outside,
}

impl ReceiverPosition {
    fn park(&mut self, observed: Route) -> Result<(), Error> {
        match observed {
            Route::Ready | Route::MotionOnly => {
                *self = Self::Outside;
                Ok(())
            }
            Route::AwaitingEvidence => Err(Error::StateChanged),
        }
    }

    fn submitted(system_receiver: bool) -> Self {
        if system_receiver {
            Self::Submitted
        } else {
            Self::BeforeMove
        }
    }

    fn require_landing(self) -> Result<(), Error> {
        if self == Self::Outside {
            Err(Error::OutsideTarget)
        } else {
            Ok(())
        }
    }
}

pub(super) fn capture_route(
    captures: [HWND; 2],
    mut authorized: impl FnMut(HWND) -> Result<bool, Error>,
) -> Result<CaptureRoute, Error> {
    let mut scoped = false;
    let mut foreign = None;
    for capture in captures.into_iter().filter(|hwnd| !hwnd.0.is_null()) {
        if authorized(capture)? {
            scoped = true;
        } else {
            foreign = Some(capture);
        }
    }
    if let Some(foreign) = foreign {
        if captures != [foreign, foreign] {
            return Err(Error::OutsideTarget);
        }
        Ok(CaptureRoute::System(foreign))
    } else if scoped {
        Ok(CaptureRoute::Scoped)
    } else {
        Ok(CaptureRoute::None)
    }
}

pub(super) fn capture_route_with_broker(
    captures: [HWND; 2],
    detached_broker: impl FnOnce() -> Option<HWND>,
    authorized: impl FnMut(HWND) -> Result<bool, Error>,
) -> Result<CaptureRoute, Error> {
    let route = capture_route(captures, authorized)?;
    if route == CaptureRoute::None
        && let Some(broker) = detached_broker()
    {
        return Ok(CaptureRoute::System(broker));
    }
    Ok(route)
}

pub(super) struct Drag {
    root: TrackedWindow,
    thread: u32,
    epoch: u64,
    witness: witness::Witness,
    visual: Option<visual::Observer>,
    receiver: Option<receiver::Receiver>,
    confirmed_in_target: bool,
    last_position: POINT,
    press_position: Option<POINT>,
    position: ReceiverPosition,
    invalid: bool,
    workspace: Option<Arc<[(TrackedDisplay, crate::DisplaySnapshot)]>>,
}

/// Keeps the accepted press subscribed to native end notifications while
/// release is pending. An injected Escape must also be released on this desktop.
/// Neither an idle queue nor a cleanup UP reports a data-operation result.
pub(super) struct RetiringDrag {
    _events: witness::Witness,
    queue: receiver::CleanupQueue,
    escape_down: Option<std::time::Instant>,
}

impl RetiringDrag {
    pub(super) fn ensure_idle(&mut self) -> Result<(), Error> {
        let idle = self.queue.ensure_idle();
        if let Some(since) = self.escape_down {
            // End the key as soon as the receiver lets go. Bound the key hold
            // even when the application ignores Escape. Only actual capture
            // release permits the subsequent owned mouse UP.
            if idle.is_err() && since.elapsed() < std::time::Duration::from_millis(120) {
                return idle;
            }
            if inject_key(ESCAPE, false, 1) != 1 {
                return Err(Error::InputRejected);
            }
            self.escape_down = None;
        }
        idle
    }
}

const ESCAPE: KeyIdentity = KeyIdentity {
    virtual_key: VK_ESCAPE.0,
    scan_code: 1,
    extended: false,
};

impl Drag {
    pub(super) fn bind_workspace(
        &mut self,
        epoch: u64,
        source: &WindowSnapshot,
        outputs: Arc<[(TrackedDisplay, crate::DisplaySnapshot)]>,
    ) {
        if self.epoch == epoch && self.root.id() == source.id && !self.invalid {
            self.workspace = Some(outputs);
        }
    }

    fn request_workspace_cancel(&mut self) -> Option<std::time::Instant> {
        let outputs = self.workspace.as_ref()?;
        let _dpi = DpiScope::new().ok()?;
        let mut cursor = POINT::default();
        // SAFETY: Read the physical cursor and key state on the original active desktop.
        unsafe { GetCursorPos(&mut cursor) }.ok()?;
        let (output, original) = outputs
            .iter()
            .find(|(_, s)| s.bounds.contains(cursor.x, cursor.y))?;
        if output.snapshot().ok()? != *original || cursor != self.last_position {
            return None;
        }
        let current = self.root.snapshot().ok()?;
        let capture = self.receiver.as_ref()?.hwnd();
        self.display_handoff(self.epoch, &current, capture).ok()?;
        // SAFETY: Check the original foreground and physical keys immediately
        // before the native cancellation. Never issue a modified Escape.
        let unmodified_left = unsafe {
            GetForegroundWindow() == current.hwnd
                && GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                && [VK_ESCAPE, VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
                    .into_iter()
                    .all(|vk| GetAsyncKeyState(i32::from(vk.0)) >= 0)
        };
        if !unmodified_left {
            return None;
        }
        (inject_key(ESCAPE, true, 1) == 1).then(std::time::Instant::now)
    }

    pub(super) fn retire(mut self) -> Option<RetiringDrag> {
        if self.receiver.is_none() {
            // The user's UP or a disconnect may precede the first MOVE after
            // Windows took capture. Bind only the live receiver of this root.
            let mut capture = gui_info(self.thread).ok()?.hwndCapture;
            if capture.0.is_null() {
                capture = self.detached_broker_capture()?;
            }
            if capture.0.is_null() || belongs(self.root.hwnd(), capture) {
                return None;
            }
            self.bind_receiver(capture).ok()?;
        }
        let escape_down = self.request_workspace_cancel();
        let mut retired = self.into_bound_cleanup()?;
        retired.escape_down = escape_down;
        Some(retired)
    }

    pub(super) fn into_bound_cleanup(self) -> Option<RetiringDrag> {
        Some(RetiringDrag {
            _events: self.witness,
            queue: self.receiver?.into_cleanup_queue(),
            escape_down: None,
        })
    }

    pub(super) fn arm(
        root: TrackedWindow,
        thread: u32,
        epoch: u64,
        point: POINT,
        observe_visual: bool,
    ) -> Option<Self> {
        // This optional capability must not turn a valid ordinary click into a
        // failure. No process/thread handles or HWND markers are created here.
        let witness = witness::Witness::arm(root.clone(), thread, epoch).ok()?;
        let visual = observe_visual
            .then(|| visual::Observer::arm(&root, thread, epoch))
            .flatten();
        // A source capture inherited from before DOWN cannot witness a transfer.
        let press_position = [gui_info(thread), gui_info(0)]
            .iter()
            .all(|info| info.as_ref().is_ok_and(|info| info.hwndCapture.0.is_null()))
            .then_some(point)
            // SAFETY: Read-only observation of the physical button before injection.
            .filter(|_| unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0);
        Some(Self {
            root,
            thread,
            epoch,
            witness,
            visual,
            receiver: None,
            confirmed_in_target: false,
            last_position: point,
            press_position,
            position: ReceiverPosition::BeforeMove,
            invalid: false,
            workspace: None,
        })
    }

    pub(super) fn committed(&mut self) {
        self.witness.committed();
        if let Some(visual) = &mut self.visual {
            visual.committed();
        }
    }

    pub(super) fn visual(&mut self, epoch: u64, primary: WindowId) -> Option<DragVisual> {
        if epoch != self.epoch || self.invalid || primary != self.root.id() {
            return None;
        }
        self.visual
            .as_mut()?
            .current(&self.root, self.thread, epoch)
    }

    pub(super) fn stop_visual(&mut self) {
        self.visual = None;
    }

    pub(super) fn handed_off(&self) -> bool {
        self.receiver.is_some()
    }

    pub(super) fn detached_broker_capture(&self) -> Option<HWND> {
        if self.invalid {
            return None;
        }
        self.witness.detached_broker_capture()
    }

    /// A removed family member must own neither the accepted press nor its
    /// current route. A pending witness only retains the existing press. MOVE
    /// and UP must still obtain their own Ready observation before a write.
    pub(super) fn remains_on_root(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
    ) -> Result<(), Error> {
        self.scope(epoch, current)?;
        self.destination(current, self.last_position)?;
        let captures = [
            gui_info(current.thread_id)?.hwndCapture,
            gui_info(0)?.hwndCapture,
        ];
        let route = capture_route_with_broker(
            captures,
            || self.detached_broker_capture(),
            |capture| Ok(belongs(current.hwnd, capture)),
        )?;
        retain_root_press(route, self.handed_off(), |receiver| {
            self.route(epoch, current, receiver, self.last_position)
        })
    }

    // Called only after SendInput accepted the exact normalized pixel. This is
    // submitted position ownership, not a claim that the APP processed a MOVE.
    pub(super) fn moved(
        &mut self,
        window: WindowId,
        point: POINT,
        system_receiver: bool,
        sample: Option<transfer::Motion>,
    ) {
        if window != self.root.id() {
            self.invalid = true;
        } else {
            if let Some(sample) = sample {
                self.witness.record_motion(sample.clone());
                if let Some(observer) = &mut self.visual {
                    observer.record_motion(sample);
                }
                self.press_position = None;
            }
            self.last_position = point;
            self.position = ReceiverPosition::submitted(system_receiver);
        }
    }

    pub(super) fn source_motion(
        &self,
        current: &WindowSnapshot,
        point: POINT,
        captures: [HWND; 2],
    ) -> Option<transfer::Motion> {
        let down = self.press_position?;
        if self.invalid
            || self.receiver.is_some()
            || current.id != self.root.id()
            || captures[0].0.is_null()
            || captures[0] != captures[1]
        {
            return None;
        }
        // SAFETY: Only the desktop's drag thresholds are read.
        let (dx, dy) = unsafe {
            (
                GetSystemMetrics(SM_CXDRAG).max(1),
                GetSystemMetrics(SM_CYDRAG).max(1),
            )
        };
        if point.x.abs_diff(down.x) < dx as u32 && point.y.abs_diff(down.y) < dy as u32 {
            return None;
        }
        self.destination(current, point).ok()?;
        let origin = PointerOrigin::from_hit(self.root.clone(), captures[0]).ok()?;
        if origin.thread_id() != self.thread {
            return None;
        }
        // SAFETY: Monotonic clock shared with out-of-context WinEvent timestamps.
        let tick = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
        if origin.capture().ok()?? != captures[0] || gui_info(0).ok()?.hwndCapture != captures[0] {
            return None;
        }
        Some(transfer::Motion {
            origin,
            tick,
            hwnd: captures[0].0 as usize,
        })
    }

    pub(super) fn route(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
        capture: HWND,
        destination: POINT,
    ) -> Result<Route, Error> {
        self.scope(epoch, current)?;
        self.destination(current, destination)?;
        self.bind_receiver(capture)?;
        let observation = self.witness.observe(epoch, capture)?;
        self.receiver.as_ref().unwrap().validate()?;
        self.destination(current, destination)?;
        witnessed_route(observation, &mut self.confirmed_in_target)
    }

    pub(super) fn display_handoff(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
        capture: HWND,
    ) -> Result<(), Error> {
        self.scope(epoch, current)?;
        self.bind_receiver(capture)?;
        // A previously entered mapped target cannot authorize release after
        // the destination starts following the workspace cursor.
        self.confirmed_in_target = false;
        let observation = self.witness.observe_source(epoch, capture)?;
        self.receiver.as_ref().unwrap().validate()?;
        if observation != witness::Observation::SourceCaptured {
            return Err(Error::CleanupPending);
        }
        self.scope(epoch, current)
    }

    pub(super) fn last_point(&self) -> POINT {
        self.last_position
    }

    fn bind_receiver(&mut self, capture: HWND) -> Result<(), Error> {
        if let Some(receiver) = &self.receiver {
            if receiver.hwnd() != capture {
                return Err(Error::OutsideTarget);
            }
            receiver.validate()?;
        } else {
            // The original strong root is retained from DOWN. Only an actual
            // foreign capture incurs the additional native identity checks.
            let origin = PointerOrigin::from_hit(self.root.clone(), self.root.hwnd())?;
            if origin.thread_id() != self.thread {
                return Err(Error::StaleTarget);
            }
            self.receiver = Some(receiver::Receiver::bind(&origin, capture)?);
        }
        Ok(())
    }

    pub(super) fn park(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
        capture: HWND,
    ) -> Result<(), Error> {
        // Windows stays at its last submitted pixel. Revalidate the live
        // receiver there even for consecutive outside samples.
        let observed = self.route(epoch, current, capture, self.last_position)?;
        self.position.park(observed)
    }

    pub(super) fn release(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
        capture: HWND,
        cursor: POINT,
        presented: impl FnOnce() -> Option<(WindowId, ScreenPoint)>,
    ) -> Result<(), Error> {
        self.position.require_landing()?;
        let route = self.route(epoch, current, capture, cursor)?;
        if route != Route::MotionOnly {
            return route.require_up();
        }
        // A source-only drag (and a gap between drop targets) may never
        // announce ENTER. End this physical press at the exact pixel reached
        // through the witnessed receiver. Windows decides the drop outcome.
        let endpoint = presented_source_point(current.id, presented())?;
        // Resolving the presented frame can observe the window family. Check
        // capture lifetime and routing again before using that observation.
        if self.route(epoch, current, capture, cursor)? == Route::AwaitingEvidence {
            return Err(Error::CleanupPending);
        }
        let _dpi = DpiScope::new()?;
        // SAFETY: Inspect the current hit without sending a message or moving the pointer.
        let hit = unsafe { WindowFromPoint(cursor) };
        let mut hit_pid = 0;
        // SAFETY: Read the native owner of this hit, including an embedded child HWND.
        unsafe { GetWindowThreadProcessId(hit, Some(&mut hit_pid)) };
        let same_source = belongs(current.hwnd, hit) && hit_pid == current.pid;
        source_release(
            self.position == ReceiverPosition::Submitted,
            Some(endpoint),
            cursor,
            same_source,
        )?;
        self.destination(current, cursor)
    }

    // A completed handoff is not an ordinary capture-free gesture. Permit only
    // the actual owned UP at its last submitted point in the original root;
    // subsequent MOVE never silently changes back to an ordinary route.
    pub(super) fn complete(
        &mut self,
        epoch: u64,
        current: &WindowSnapshot,
        destination: POINT,
    ) -> Result<(), Error> {
        self.position.require_landing()?;
        self.scope(epoch, current)?;
        self.destination(current, destination)?;
        let receiver = self.receiver.as_ref().ok_or(Error::OutsideTarget)?.hwnd();
        let observation = self.witness.observe(epoch, receiver)?;
        let captures = [
            gui_info(current.thread_id)?.hwndCapture,
            gui_info(0)?.hwndCapture,
        ];
        // SAFETY: Read-only foreground and capture provenance checks. No
        // message or marker is sent to the former system receiver.
        let foreground = unsafe { GetForegroundWindow() };
        ended_route(
            self.confirmed_in_target,
            observation,
            current.hwnd,
            foreground,
            captures,
            |capture| {
                let mut capture_pid = 0;
                // SAFETY: Read-only process query; the retained root is revalidated.
                unsafe { GetWindowThreadProcessId(capture, Some(&mut capture_pid)) };
                Ok(belongs(current.hwnd, capture) && capture_pid == current.pid)
            },
        )?;
        self.scope(epoch, current)?;
        self.destination(current, destination)
    }

    fn scope(&self, epoch: u64, current: &WindowSnapshot) -> Result<(), Error> {
        if self.invalid
            || epoch != self.epoch
            || current.id != self.root.id()
            || current.thread_id != self.thread
        {
            return Err(Error::StaleInput);
        }
        self.root.validate()
    }

    fn destination(&self, current: &WindowSnapshot, destination: POINT) -> Result<(), Error> {
        let _dpi = DpiScope::new()?;
        // SAFETY: A completed receiver can disappear or yield foreground. The
        // old retained root must still be the actual foreground root.
        if unsafe { GetForegroundWindow() } != current.hwnd {
            return Err(Error::NotForeground);
        }
        let mut cursor = POINT::default();
        // SAFETY: Read-only physical cursor query into caller-owned storage.
        unsafe { GetCursorPos(&mut cursor) }
            .map_err(|e| Error::native("read system drag cursor", e))?;
        // SAFETY: Read only the fixed physical left-button state. This does not
        // identify a concurrent person's same-button press; native ownership
        // remains cooperative and the witness must still match this gesture.
        let left_down = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0;
        if !same_position(cursor, self.last_position, left_down) {
            return Err(Error::OutsideTarget);
        }
        for point in [cursor, destination] {
            if !current.client.contains(point.x, point.y) {
                return Err(Error::OutsideTarget);
            }
            // SAFETY: Read-only hit test; neither the receiver nor APP is messaged.
            let hit = unsafe { WindowFromPoint(point) };
            if !belongs(current.hwnd, hit) {
                return Err(Error::OutsideTarget);
            }
        }
        self.root.validate()?;
        Ok(())
    }
}

fn ended_route(
    confirmed_in_target: bool,
    observation: witness::Observation,
    root: HWND,
    foreground: HWND,
    captures: [HWND; 2],
    mut same_root: impl FnMut(HWND) -> Result<bool, Error>,
) -> Result<(), Error> {
    if !confirmed_in_target {
        return Err(Error::OutsideTarget);
    }
    if foreground != root {
        return Err(Error::NotForeground);
    }
    for capture in captures.into_iter().filter(|capture| !capture.0.is_null()) {
        if !same_root(capture)? {
            return Err(Error::OutsideTarget);
        }
    }
    match observation {
        witness::Observation::Ended => Ok(()),
        witness::Observation::Pending
        | witness::Observation::SourceCaptured
        | witness::Observation::InTarget => Err(Error::CleanupPending),
        witness::Observation::Invalid => Err(Error::OutsideTarget),
    }
}

fn retain_root_press(
    capture: CaptureRoute,
    handed_off: bool,
    verify: impl FnOnce(HWND) -> Result<Route, Error>,
) -> Result<(), Error> {
    match capture {
        CaptureRoute::System(receiver) => verify(receiver).map(|_| ()),
        CaptureRoute::Scoped | CaptureRoute::None if handed_off => Err(Error::OutsideTarget),
        CaptureRoute::Scoped | CaptureRoute::None => Ok(()),
    }
}

fn witnessed_route(
    observation: witness::Observation,
    confirmed: &mut bool,
) -> Result<Route, Error> {
    match observation {
        witness::Observation::InTarget => {
            *confirmed = true;
            Ok(Route::Ready)
        }
        witness::Observation::SourceCaptured => Ok(Route::MotionOnly),
        witness::Observation::Pending => Ok(Route::AwaitingEvidence),
        witness::Observation::Ended | witness::Observation::Invalid => Err(Error::OutsideTarget),
    }
}

fn same_position(current: POINT, submitted: POINT, left_down: bool) -> bool {
    left_down && current.x == submitted.x && current.y == submitted.y
}

fn source_release(
    moved_to_receiver: bool,
    endpoint: Option<ScreenPoint>,
    cursor: POINT,
    same_source: bool,
) -> Result<(), Error> {
    if !same_source {
        return Err(Error::OutsideTarget);
    }
    if moved_to_receiver
        && endpoint
            == Some(ScreenPoint {
                x: cursor.x,
                y: cursor.y,
            })
    {
        Ok(())
    } else {
        Err(Error::CleanupPending)
    }
}

fn presented_source_point(
    source: WindowId,
    presented: Option<(WindowId, ScreenPoint)>,
) -> Result<ScreenPoint, Error> {
    match presented {
        Some((id, point)) if id == source => Ok(point),
        Some(_) => Err(Error::OutsideTarget),
        None => Err(Error::CleanupPending),
    }
}

#[cfg(test)]
mod tests;
