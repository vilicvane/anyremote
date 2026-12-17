//! Tracks the source, destination and capture lifecycle of one accepted press.
//!
//! The hook stores only bounded WinEvent scalars while armed. UIA content,
//! clipboard data and drag payloads are never queried. The caller separately
//! validates the keyboard epoch, held left button, geometry and actual receiver.

use crate::{Error, TrackedWindow, input::capture::PointerOrigin};
use std::{
    sync::{Arc, Condvar, Mutex, Weak},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HWND, System::SystemInformation::GetTickCount, UI::WindowsAndMessaging::*,
};

const CAPACITY: usize = 32;
pub(crate) mod after_submit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) kind: u32,
    pub(crate) hwnd: usize,
    pub(crate) object: i32,
    pub(crate) child: i32,
    pub(crate) thread: u32,
    pub(crate) time: u32,
}

#[derive(Default)]
struct Inbox {
    confirmed_start: Option<Event>,
    events: [Option<Event>; CAPACITY],
    len: usize,
    overflow: bool,
}

struct Armed {
    submitted: std::sync::OnceLock<u32>,
    start_hook: std::sync::atomic::AtomicUsize,
    root: usize,
    thread: u32,
    receiver: std::sync::atomic::AtomicUsize,
    inbox: Mutex<Inbox>,
    arrived: Condvar,
    visual: Option<Mutex<super::visual::Lifetime>>,
}

/// One input controller owns a desktop, so a tracker needs only one armed slot.
#[derive(Default)]
pub(crate) struct Registry(Mutex<Weak<Armed>>);

impl Registry {
    fn disarm(&self, armed: &Arc<Armed>) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.ptr_eq(&Arc::downgrade(armed)) {
            *slot = Weak::new();
        }
    }

    fn arm(&self, root: usize, thread: u32, visual: bool) -> Result<Arc<Armed>, Error> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.upgrade().is_some() {
            return Err(Error::ControllerBusy);
        }
        let state = Arc::new(Armed {
            submitted: Default::default(),
            start_hook: Default::default(),
            root,
            thread,
            receiver: Default::default(),
            inbox: Mutex::default(),
            arrived: Condvar::new(),
            visual: visual.then(Mutex::default),
        });
        *slot = Arc::downgrade(&state);
        Ok(state)
    }

    /// Called on the existing WinEvent thread. No native queries or allocations.
    pub(crate) fn record(&self, event: Event) -> bool {
        if !matches!(
            event.kind,
            EVENT_OBJECT_DRAGSTART
                | EVENT_OBJECT_DRAGENTER
                | EVENT_OBJECT_DRAGLEAVE
                | EVENT_OBJECT_DRAGCANCEL
                | EVENT_OBJECT_DRAGCOMPLETE
                | EVENT_OBJECT_DRAGDROPPED
                | EVENT_SYSTEM_CAPTURESTART
                | EVENT_SYSTEM_CAPTUREEND
                | EVENT_SYSTEM_FOREGROUND
                | EVENT_SYSTEM_DESKTOPSWITCH
                | EVENT_OBJECT_DESTROY
                | EVENT_OBJECT_HIDE
        ) {
            return false;
        }
        let Some(armed) = self.0.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else {
            return false;
        };
        if matches!(event.kind, EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE)
            && event.object == OBJID_WINDOW.0
            && event.child == 0
            && event.hwnd != 0
            && let Some(visual) = &armed.visual
        {
            visual
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .closed(event.hwnd);
        }
        let relevant = match event.kind {
            // A concurrent source makes it ambiguous which operation a shared
            // system receiver is servicing, even inside the same desktop.
            EVENT_OBJECT_DRAGSTART => true,
            // ENTER and LEAVE identify the drop target. The artwork is bound
            // to the source press and its system capture for the entire drag.
            EVENT_OBJECT_DRAGENTER => armed.visual.is_none(),
            EVENT_OBJECT_DRAGLEAVE => armed.visual.is_none() && event.thread == armed.thread,
            EVENT_OBJECT_DRAGCANCEL | EVENT_OBJECT_DRAGCOMPLETE | EVENT_OBJECT_DRAGDROPPED => {
                event.thread == armed.thread
            }
            EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_CAPTUREEND => true,
            EVENT_SYSTEM_FOREGROUND => event.hwnd != armed.root,
            EVENT_SYSTEM_DESKTOPSWITCH => true,
            EVENT_OBJECT_DESTROY => {
                event.hwnd != 0 && event.object == OBJID_WINDOW.0 && event.child == 0
            }
            _ => false,
        };
        if !relevant {
            return false;
        }
        let mut inbox = armed.inbox.lock().unwrap_or_else(|e| e.into_inner());
        // A capture can be destroyed between its start and the first live
        // receiver query. Other windows closing do not consume a press's budget.
        if event.kind == EVENT_OBJECT_DESTROY
            && event.hwnd != armed.receiver.load(std::sync::atomic::Ordering::Acquire)
            && !inbox.events[..inbox.len]
                .iter()
                .flatten()
                .any(|e| e.kind == EVENT_SYSTEM_CAPTURESTART && e.hwnd == event.hwnd)
        {
            return false;
        }
        let index = inbox.len;
        if index == CAPACITY {
            inbox.overflow = true;
        } else {
            inbox.events[index] = Some(event);
            inbox.len += 1;
        }
        armed.arrived.notify_one();
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Observation {
    /// The committed press can still acquire its source, destination or capture event.
    Pending,
    /// The source started this drag and this receiver took capture. The pointer
    /// can traverse the original root before the APP identifies a drop target.
    SourceCaptured,
    /// Source START, current same-root ENTER and this receiver's capture are witnessed.
    InTarget,
    /// A native completion/cancellation/drop or witnessed receiver capture end arrived.
    Ended,
    /// Conflicting, stale, overflowed or otherwise ambiguous evidence cannot recover.
    Invalid,
}

#[derive(Default)]
struct Model {
    confirmed_start: Option<Event>,
    started: Option<Event>,
    entered: Option<Event>,
    capture: Option<Event>,
    ended: Option<u32>,
    invalid: bool,
}

impl Model {
    fn fresh(&self, event: Event, boundary: u32) -> bool {
        let elapsed = event.time.wrapping_sub(boundary);
        if elapsed == 0 {
            return event.kind == EVENT_OBJECT_DRAGSTART && self.confirmed_start == Some(event);
        }
        elapsed < (1 << 31)
    }

    fn observe(&self) -> Observation {
        if self.invalid {
            Observation::Invalid
        } else if self.ended.is_some() {
            Observation::Ended
        } else if self.started.is_some() && self.entered.is_some() && self.capture.is_some() {
            Observation::InTarget
        } else if self.started.is_some() && self.capture.is_some() {
            Observation::SourceCaptured
        } else {
            Observation::Pending
        }
    }

    fn event(&mut self, event: Event, boundary: u32, receiver: usize) {
        if self.invalid {
            return;
        }
        if let Some(end) = self.ended {
            if not_before(event.time, end)
                && matches!(
                    event.kind,
                    EVENT_OBJECT_DRAGSTART
                        | EVENT_SYSTEM_CAPTURESTART
                        | EVENT_SYSTEM_FOREGROUND
                        | EVENT_SYSTEM_DESKTOPSWITCH
                )
            {
                self.invalid = true;
            }
            return;
        }
        // The original child can capture before handoff. Once the system
        // receiver acquired capture, a newer capture on another window ends it.
        if event.hwnd != receiver
            && event.kind == EVENT_SYSTEM_CAPTURESTART
            && self
                .capture
                .is_some_and(|bound| not_before(event.time, bound.time))
        {
            self.invalid = true;
            return;
        }
        if matches!(
            event.kind,
            EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_CAPTUREEND | EVENT_OBJECT_DESTROY
        ) && event.hwnd != receiver
        {
            return;
        }
        if !self.fresh(event, boundary) {
            self.invalid = true;
            return;
        }
        match event.kind {
            EVENT_OBJECT_DRAGSTART => {
                if self.started.is_some()
                    || self
                        .capture
                        .is_some_and(|capture| !not_before(capture.time, event.time))
                {
                    self.invalid = true;
                } else {
                    self.started = Some(event);
                }
            }
            EVENT_OBJECT_DRAGENTER => {
                if self
                    .started
                    .is_some_and(|start| not_before(event.time, start.time))
                {
                    self.entered = Some(event);
                } else {
                    self.invalid = true;
                }
            }
            EVENT_OBJECT_DRAGLEAVE => self.entered = None,
            EVENT_OBJECT_DRAGCANCEL | EVENT_OBJECT_DRAGCOMPLETE | EVENT_OBJECT_DRAGDROPPED => {
                self.ended = Some(event.time);
            }
            EVENT_SYSTEM_CAPTURESTART if event.hwnd == receiver => {
                // A different thread's capture notification can be delivered
                // before the source notification. Keep it pending, then check
                // the native timestamps when START arrives.
                if self.capture.is_none()
                    && self
                        .started
                        .is_none_or(|start| not_before(event.time, start.time))
                {
                    self.capture = Some(event);
                } else {
                    self.invalid = true;
                }
            }
            EVENT_SYSTEM_CAPTUREEND | EVENT_OBJECT_DESTROY if event.hwnd == receiver => {
                self.ended = Some(event.time);
            }
            EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH => self.invalid = true,
            _ => {}
        }
    }
}

pub(super) fn not_before(time: u32, earlier: u32) -> bool {
    time.wrapping_sub(earlier) < (1 << 31)
}

pub(super) struct Witness {
    root: TrackedWindow,
    press: u64,
    boundary: u32,
    armed: Arc<Armed>,
    committed: bool,
    receiver: Option<usize>,
    receiver_thread: Option<u32>,
    source: Option<PointerOrigin>,
    target: Option<PointerOrigin>,
    model: Model,
    transfer: super::transfer::Transfer,
    visual_reader: bool,
}

impl Witness {
    /// Prepare immediately before the one accepted DOWN, then commit only after
    /// native insertion succeeded. Dropping this value disarms the hook slot.
    pub(super) fn arm(root: TrackedWindow, thread: u32, press: u64) -> Result<Self, Error> {
        Self::start(root, thread, press, false)
    }

    pub(super) fn arm_visual(root: TrackedWindow, thread: u32, press: u64) -> Result<Self, Error> {
        Self::start(root, thread, press, true)
    }

    fn start(
        root: TrackedWindow,
        thread: u32,
        press: u64,
        visual_reader: bool,
    ) -> Result<Self, Error> {
        if press == 0 || thread == 0 {
            return Err(Error::StaleInput);
        }
        // SAFETY: Read-only monotonic Windows tick count, same domain as WinEvent time.
        let boundary = unsafe { GetTickCount() };
        let registry = if visual_reader {
            root.visual_witness_registry()
        } else {
            root.drag_witness_registry()
        };
        let armed = registry.arm(root.hwnd().0 as usize, thread, visual_reader)?;
        Ok(Self {
            root,
            press,
            boundary,
            armed,
            committed: false,
            receiver: None,
            receiver_thread: None,
            source: None,
            target: None,
            model: Model::default(),
            transfer: Default::default(),
            visual_reader,
        })
    }

    pub(super) fn committed(&mut self) {
        if self.committed {
            self.model.invalid = true;
            return;
        }
        self.committed = true;
        // A newly registered hook cannot receive STARTs generated before the
        // accepted DOWN. Later ticks already have an independent time boundary.
        // SAFETY: Reads the WinEvent monotonic clock.
        if unsafe { GetTickCount() } == self.boundary {
            let _ = self.armed.submitted.set(self.boundary);
            self.root.refresh_submitted_hooks();
        }
    }

    pub(super) fn record_motion(&mut self, motion: super::transfer::Motion) {
        self.transfer.record_motion(motion);
    }

    pub(super) fn admit_visual(&self, hwnd: usize) -> bool {
        self.armed
            .visual
            .as_ref()
            .is_some_and(|visual| visual.lock().unwrap_or_else(|e| e.into_inner()).admit(hwnd))
    }

    /// Discovers a live out-of-process drag broker capture (`"DragWindow"`)
    /// when a detached lifted-input queue leaves the source and foreground
    /// Win32 thread queues reporting no mouse capture.
    pub(super) fn detached_broker_capture(&self) -> Option<HWND> {
        if !self.committed || self.model.invalid || self.model.ended.is_some() {
            return None;
        }

        let (overflow, len, events) = {
            let inbox = self.armed.inbox.lock().unwrap_or_else(|e| e.into_inner());
            (inbox.overflow, inbox.len, inbox.events)
        };
        if overflow {
            return None;
        }

        let mut candidate = self
            .model
            .capture
            .map(|capture| (capture.hwnd, capture.thread));
        for event in events[..len].iter().copied().flatten() {
            let elapsed = event.time.wrapping_sub(self.boundary);
            let fresh = elapsed > 0 && elapsed < (1 << 31);
            match event.kind {
                EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH => return None,
                EVENT_OBJECT_DRAGCANCEL | EVENT_OBJECT_DRAGCOMPLETE | EVENT_OBJECT_DRAGDROPPED => {
                    return None;
                }
                EVENT_SYSTEM_CAPTURESTART => {
                    if !fresh || event.hwnd == 0 || candidate.is_some() {
                        return None;
                    }
                    if !super::receiver::receiver_class(HWND(event.hwnd as _)) {
                        return None;
                    }
                    candidate = Some((event.hwnd, event.thread));
                }
                EVENT_SYSTEM_CAPTUREEND | EVENT_OBJECT_DESTROY => {
                    if candidate.is_some_and(|(hwnd, _)| hwnd == event.hwnd) {
                        candidate = None;
                    } else if event.kind == EVENT_SYSTEM_CAPTUREEND {
                        return None;
                    }
                }
                _ => {}
            }
        }

        let (hwnd, tid) = candidate?;
        if self.receiver.is_some_and(|bound| bound != hwnd) {
            return None;
        }

        let capture = HWND(hwnd as _);
        if !super::receiver::receiver_class(capture) {
            return None;
        }

        // SAFETY: Read-only thread identity query of a candidate capture HWND.
        if unsafe { GetWindowThreadProcessId(capture, None) } != tid {
            return None;
        }
        if crate::input::gui_info(tid).ok()?.hwndCapture != capture {
            return None;
        }

        Some(capture)
    }

    pub(super) fn observe(&mut self, press: u64, receiver: HWND) -> Result<Observation, Error> {
        self.observe_events(press, receiver, false)
    }

    /// Desktop capture validates the visible destination independently. A target's
    /// accessibility events neither identify the source press nor authorize a drop.
    pub(super) fn observe_source(
        &mut self,
        press: u64,
        receiver: HWND,
    ) -> Result<Observation, Error> {
        // Workspace routing checks the actual landing on each input. Drop any
        // target retained by a preceding mapped-window observation before we
        // start ignoring ENTER/LEAVE. Keep the original source and capture.
        self.target = None;
        self.model.entered = None;
        let deadline = Instant::now() + Duration::from_millis(60);
        loop {
            let observation = self.observe_events(press, receiver, true)?;
            if observation != Observation::Pending || Instant::now() >= deadline {
                return Ok(observation);
            }
            // Only the first unresolved native handoff waits. The hook runs on
            // the tracker's independent thread; a missing provider has a deadline.
            let inbox = self.armed.inbox.lock().unwrap_or_else(|e| e.into_inner());
            drop(
                self.armed
                    .arrived
                    .wait_timeout_while(
                        inbox,
                        deadline.saturating_duration_since(Instant::now()),
                        |inbox| inbox.len == 0 && !inbox.overflow,
                    )
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    fn observe_events(
        &mut self,
        press: u64,
        receiver: HWND,
        source_only: bool,
    ) -> Result<Observation, Error> {
        if press != self.press || !self.committed || receiver.0.is_null() {
            self.model.invalid = true;
        }
        let receiver = receiver.0 as usize;
        if self.receiver.is_some_and(|previous| previous != receiver) {
            self.model.invalid = true;
        }
        self.receiver = Some(receiver);
        self.armed
            .receiver
            .store(receiver, std::sync::atomic::Ordering::Release);
        if self.receiver_thread.is_none() && !self.model.invalid {
            // SAFETY: Read-only query of the receiver the caller independently
            // validates. This binds event provenance, not system image trust.
            let thread = unsafe { GetWindowThreadProcessId(HWND(receiver as _), None) };
            if thread == 0 {
                self.model.invalid = true;
                return Err(Error::StaleTarget);
            }
            self.receiver_thread = Some(thread);
        }
        self.root.validate()?;
        if let Some(source) = &self.source {
            source.validate_hit()?;
        }
        if let Some(target) = &self.target {
            target.validate_hit()?;
        }
        let inbox = {
            let mut inbox = self.armed.inbox.lock().unwrap_or_else(|e| e.into_inner());
            if self.armed.submitted.get().is_some()
                && self.model.confirmed_start.is_none()
                && inbox.events[..inbox.len].iter().flatten().any(|e| {
                    e.kind == EVENT_OBJECT_DRAGSTART
                        && e.thread == self.armed.thread
                        && e.time == self.boundary
                })
            {
                // Give the independent callback the existing native handoff budget.
                // Missing the registration window leaves the timestamp ambiguous.
                (inbox, _) = self
                    .armed
                    .arrived
                    .wait_timeout_while(inbox, Duration::from_millis(60), |i| {
                        i.confirmed_start.is_none() && !i.overflow
                    })
                    .unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut *inbox)
        };
        if let Some(start) = inbox.confirmed_start {
            self.model.invalid |= self.model.confirmed_start.replace(start).is_some();
        }
        self.model.invalid |= inbox.overflow;
        for event in inbox.events.into_iter().flatten() {
            if self.model.invalid {
                break;
            }
            if source_only && matches!(event.kind, EVENT_OBJECT_DRAGENTER | EVENT_OBJECT_DRAGLEAVE)
            {
                continue;
            }
            if self.model.ended.is_some() {
                self.model.event(event, self.boundary, receiver);
                continue;
            }
            if !self.matches_capture_thread(event, receiver) {
                self.model.invalid = true;
                break;
            }
            self.transfer.event(event, self.boundary, receiver);
            if matches!(
                event.kind,
                EVENT_OBJECT_DRAGSTART
                    | EVENT_OBJECT_DRAGENTER
                    | EVENT_OBJECT_DRAGLEAVE
                    | EVENT_OBJECT_DRAGCANCEL
                    | EVENT_OBJECT_DRAGCOMPLETE
                    | EVENT_OBJECT_DRAGDROPPED
            ) {
                // This binds only a capture-purpose identity under the existing
                // authorized strong root. It creates no catalog/input grant.
                // Reject old/ambiguous events before installing any private
                // child marker. Provider object IDs are not lifetime IDs (the
                // observed native START and COMPLETE had different values).
                if !self.model.fresh(event, self.boundary) {
                    self.model.invalid = true;
                    break;
                }
                let member = match self.member(event) {
                    Ok(member) => member,
                    Err(error) => {
                        self.model.invalid = true;
                        return Err(error);
                    }
                };
                match event.kind {
                    EVENT_OBJECT_DRAGSTART => self.source = Some(member),
                    EVENT_OBJECT_DRAGENTER => self.target = Some(member),
                    EVENT_OBJECT_DRAGLEAVE => self.target = None,
                    _ => {}
                }
            }
            self.model.event(event, self.boundary, receiver);
        }
        self.root.validate()?;
        let observation = self.model.observe();
        // This source need not implement a drop-target provider. The alternate
        // proof never supplies ENTER or an accepted drop destination.
        if observation == Observation::Pending
            && self.model.capture.is_some_and(|capture| {
                self.transfer.witnessed(capture)
                    || (capture.thread == self.armed.thread
                        && self.receiver_thread == Some(self.armed.thread)
                        && self.transfer.direct_handoff()
                        && super::receiver::ole_clipboard_class(HWND(receiver as _)))
                    || (self.transfer.direct_handoff()
                        && super::receiver::receiver_class(HWND(receiver as _)))
            })
        {
            Ok(Observation::SourceCaptured)
        } else {
            Ok(observation)
        }
    }

    fn matches_capture_thread(&self, event: Event, receiver: usize) -> bool {
        !matches!(
            event.kind,
            EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_CAPTUREEND
        ) || event.hwnd != receiver
            || Some(event.thread) == self.receiver_thread
    }

    fn member(&mut self, event: Event) -> Result<PointerOrigin, Error> {
        if event.hwnd == 0 || event.child < 0 || event.thread != self.armed.thread {
            self.model.invalid = true;
            return Err(Error::OutsideTarget);
        }
        let hwnd = HWND(event.hwnd as _);
        // SAFETY: Read the current owner before creating any capture-purpose
        // identity on a child. The origin retains the original thread handle.
        if unsafe { GetWindowThreadProcessId(hwnd, None) } != self.armed.thread {
            return Err(Error::OutsideTarget);
        }
        let member = PointerOrigin::from_hit(self.root.clone(), hwnd)?;
        if member.thread_id() != self.armed.thread {
            self.model.invalid = true;
            return Err(Error::OutsideTarget);
        }
        Ok(member)
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        // A callback may briefly retain the old buffer after the press ends.
        // It cannot reserve the slot against a new press or publish to that press.
        let registry = if self.visual_reader {
            self.root.visual_witness_registry()
        } else {
            self.root.drag_witness_registry()
        };
        registry.disarm(&self.armed);
        if self.armed.submitted.get().is_some() {
            self.root.refresh_submitted_hooks();
        }
    }
}

#[cfg(test)]
mod tests;
