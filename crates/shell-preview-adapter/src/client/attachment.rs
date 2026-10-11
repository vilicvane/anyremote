//! Attach the Shell flyout to an existing APP client's UI thread and HWND.

use std::{collections::VecDeque, marker::PhantomData, rc::Rc, sync::atomic::AtomicUsize};

use super::*;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};

/// APP-input boundary negotiated with the existing client's ordered transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    OpenPreview,
    Focus(bool),
    /// Source acknowledged cancellation and owns no preview pointer button.
    /// Notification only: the callback's return value is ignored.
    Released,
}

pub struct Callbacks {
    /// Start cancellation on the first call for an intent. Return true only
    /// after the existing APP channel acknowledges all previously owned input.
    /// Called again by `refresh` when that channel publishes another ACK.
    pub boundary: Box<dyn FnMut(Boundary) -> bool>,
    /// Root and associated local popup membership, evaluated on the UI thread.
    pub is_family: Box<dyn Fn(HWND) -> bool>,
    /// Fail closed: close both transports and the existing APP client. The
    /// callback should post teardown, rather than destroy the owner reentrantly.
    pub stopped: Box<dyn FnMut(&str)>,
}

pub(super) struct Attached {
    pub(super) callbacks: Callbacks,
    pub(super) pending: VecDeque<(Boundary, Command)>,
    held: bool,
    next_fence: u64,
    pub(super) release_requested: bool,
    pub(super) release_ack: Option<u64>,
    pub(super) preview_ready: bool,
    pub(super) open_ack: Option<u64>,
}

/// One thread-bound attachment, owned by the existing APP client's UI state.
///
/// The caller must configure a unique explicit process AppUserModelID before
/// creating its main window. Forward messages to `handle_message` before the
/// original WndProc, and continue its normal handling when this returns None.
/// Call `refresh` after APP input ACKs and block new APP input while
/// `blocks_app_input` is true. The caller retains the endpoint and runtime;
/// dropping this object must be followed by closing the auxiliary connection.
///
/// This never changes the owner's GWLP_USERDATA, caption, image, geometry,
/// DPI or keyboard routing, and never destroys the owner. Drop on the creating
/// UI thread before the caller's callback state or HWND is destroyed.
pub struct Attachment {
    state: Box<RefCell<State>>,
    _updates: UpdateTask,
    thread: u32,
    cookie: usize,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Attachment {
    pub fn attach(
        owner: HWND,
        app_id: &str,
        commands: mpsc::Sender<Command>,
        updates: watch::Receiver<Arc<Update>>,
        callbacks: Callbacks,
    ) -> anyhow::Result<Self> {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(owner, Some(&mut process)) };
        anyhow::ensure!(
            thread == unsafe { GetCurrentThreadId() }
                && process == unsafe { GetCurrentProcessId() },
            "Shell attachment requires an owned HWND on the current UI thread"
        );
        let runtime = tokio::runtime::Handle::try_current()
            .context("attachment requires an entered Tokio runtime")?;
        let current = updates.borrow().clone();
        let pending = Arc::new(AtomicBool::new(false));
        let mut state = Box::new(RefCell::new(State {
            attached: Some(Attached {
                callbacks,
                pending: VecDeque::new(),
                held: false,
                next_fence: current.input_ack,
                release_requested: false,
                release_ack: None,
                preview_ready: false,
                open_ack: None,
            }),
            app: None,
            app_display: Vec::new(),
            app_capture: None,
            local_active: false,
            focus_request: 0,
            focus_initialized: false,
            remote_focus_revision: None,
            remote_focus_ack: 0,
            last_external: unsafe { GetForegroundWindow() },
            configured_dpi: 0,
            fitted_dpi: 0,
            fitted_size: [0; 2],
            commands,
            updates: updates.clone(),
            current,
            display_bgra: Vec::new(),
            background_bgr: [0; 3],
            notification_pending: pending.clone(),
            captured_generation: None,
            disconnected: false,
            closing: false,
            error: None,
            owner,
            anchor: None,
            popup: None,
            popup_rect: None,
            popup_epoch: 0,
            hover_open: false,
            hover_has_frame: false,
            hover_blocked: false,
            hover_foreground: HWND::default(),
        }));
        let popup = PreviewPopup::new(
            owner,
            (&mut *state as *mut RefCell<State>).cast(),
            Some(popup_proc),
        )?;
        let popup_window = popup.hwnd();
        state.borrow_mut().popup = Some(popup);
        match HoverAnchor::new(owner, app_id, popup_window) {
            Ok(anchor) => state.borrow_mut().anchor = Some(anchor),
            Err(error) => {
                let popup = state.borrow_mut().popup.take();
                drop(popup);
                return Err(error);
            }
        }
        let window = owner.0 as usize;
        static NEXT_COOKIE: AtomicUsize = AtomicUsize::new(1);
        let cookie = NEXT_COOKIE.fetch_add(1, Ordering::Relaxed);
        let (cancel, mut cancelled) = oneshot::channel();
        let task = runtime.spawn(async move {
            let mut updates = updates;
            loop {
                tokio::select! {
                    _ = &mut cancelled => break,
                    result = updates.changed() => {
                        if result.is_err() {
                            let _ = unsafe { PostMessageW(Some(HWND(window as _)), DISCONNECTED, WPARAM(cookie), LPARAM(0)) };
                            break;
                        }
                        if !pending.swap(true, Ordering::AcqRel)
                            && unsafe { PostMessageW(Some(HWND(window as _)), FRAME_READY, WPARAM(cookie), LPARAM(0)) }.is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        let attachment = Self {
            state,
            _updates: UpdateTask {
                cancel: Some(cancel),
                task,
            },
            thread,
            cookie,
            _thread_bound: PhantomData,
        };
        unsafe {
            PostMessageW(Some(owner), FRAME_READY, WPARAM(cookie), LPARAM(0))?;
            PostMessageW(Some(owner), HOVER_WAKE, WPARAM(0), LPARAM(0))?;
        }
        Ok(attachment)
    }

    /// Retry a pending APP-input boundary after the APP channel receives an ACK.
    pub fn refresh(&self) {
        debug_assert_eq!(self.thread, unsafe { GetCurrentThreadId() });
        if let Ok(mut state) = self.state.try_borrow_mut() {
            unsafe { state.pump_boundaries() };
        }
    }

    pub fn blocks_app_input(&self) -> bool {
        self.state.try_borrow().map_or(true, |state| {
            state.closing
                || state.disconnected
                || !state.focus_initialized
                || state.attached.as_ref().is_some_and(|a| a.held)
        })
    }

    /// Handle only attachment messages; never swallow owner rendering/input.
    /// Native activation and DPI notifications still reach the original WndProc.
    ///
    /// # Safety
    /// Call from the owner's WndProc with its unchanged native message values.
    pub unsafe fn handle_message(&self, message: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        debug_assert_eq!(self.thread, unsafe { GetCurrentThreadId() });
        if matches!(message, FRAME_READY | DISCONNECTED) && wp.0 != self.cookie {
            return Some(LRESULT(0));
        }
        let Ok(mut state) = self.state.try_borrow_mut() else {
            return None;
        };
        if state.closing {
            return matches!(
                message,
                FRAME_READY | DISCONNECTED | HOVER_OPEN | HOVER_WAKE | FOCUS_CHECK
            )
            .then_some(LRESULT(0));
        }
        let owner = state.owner;
        unsafe {
            match message {
                FRAME_READY => {
                    state.notification_pending.store(false, Ordering::Release);
                    let current = state.updates.borrow_and_update().clone();
                    if let Some(reason) = &current.unavailable {
                        state.error = Some(reason.clone());
                        state.close(owner);
                        return Some(LRESULT(0));
                    }
                    if state.focus_initialized {
                        state.check_focus();
                    }
                    state.apply_attached_frame(current);
                    state.pump_boundaries();
                    if let Err(error) = state.show_hover_frame() {
                        state.error = Some(format!("Cannot present taskbar video: {error:#}"));
                        state.close(owner);
                    }
                    Some(LRESULT(0))
                }
                DISCONNECTED => {
                    state.error = Some("Shell connection disconnected".into());
                    state.close(owner);
                    state.disconnected = true;
                    Some(LRESULT(0))
                }
                HOVER_OPEN => {
                    let mut point = POINT::default();
                    if GetCursorPos(&mut point).is_ok()
                        && state
                            .anchor
                            .as_ref()
                            .and_then(HoverAnchor::button_rect)
                            .is_some_and(|r| contains(r, point))
                    {
                        state.open_hover();
                        state.pump_boundaries();
                    }
                    Some(LRESULT(0))
                }
                HOVER_WAKE => {
                    if let Err(error) = state.hover_wake(wp.0, lp) {
                        state.error = Some(format!("Taskbar hover mapping: {error:#}"));
                        state.blur(owner);
                    }
                    state.pump_boundaries();
                    Some(LRESULT(0))
                }
                FOCUS_CHECK => {
                    state.check_focus();
                    state.pump_boundaries();
                    Some(LRESULT(0))
                }
                WM_ACTIVATE | WM_SETFOCUS | WM_KILLFOCUS => {
                    // Establish the boundary before native activation returns:
                    // the initiating WM_LBUTTONDOWN follows this synchronously.
                    // Deferring it would let the old APP channel enqueue that
                    // click, only to erase it when cancellation starts later.
                    state.check_focus();
                    state.pump_boundaries();
                    None
                }
                WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                    state.blur(owner);
                    if let Some(anchor) = &mut state.anchor {
                        anchor.invalidate();
                    }
                    let _ = PostMessageW(Some(owner), HOVER_WAKE, WPARAM(0), LPARAM(0));
                    None
                }
                WM_NCDESTROY => {
                    state.close(owner);
                    None
                }
                _ => None,
            }
        }
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        debug_assert_eq!(self.thread, unsafe { GetCurrentThreadId() });
        if let Some(cancel) = self._updates.cancel.take() {
            let _ = cancel.send(());
        }
        self._updates.task.abort();
        let (anchor, popup) = {
            let mut state = self.state.borrow_mut();
            let owner = state.owner;
            unsafe { state.close(owner) };
            (state.anchor.take(), state.popup.take())
        };
        // Destroy our HWNDs while their RefCell callback state is still alive.
        drop((anchor, popup));
    }
}

impl State {
    unsafe fn apply_attached_frame(&mut self, current: Arc<Update>) {
        unsafe { self.apply_app(current.app.clone()) };
        let popup_gesture_ended = self.captured_generation.is_some()
            && self.captured_generation != current.surface.as_ref().map(|s| s.generation);
        if popup_gesture_ended {
            // The same last snapshot may retire the held surface and carry
            // Shell's final focus destination. Release first, then reconsider
            // the focus change previously deferred by apply_app while held.
            unsafe { self.blur(self.owner) };
        }
        self.apply_update(current);
        if popup_gesture_ended && let Some(info) = self.app.as_ref().map(|app| app.info.clone()) {
            unsafe { self.apply_remote_focus(&info) };
        }
    }

    pub(super) unsafe fn queue_initial_focus(&mut self, command: Command) {
        if unsafe { self.queue_boundary(command) } {
            let pending = &mut self.attached.as_mut().unwrap().pending;
            // A hover may arrive while the connection still has only its local
            // placeholder snapshot. Initialize focus before that deferred Open:
            // WindowFocus cancels a native preview when processed by the source.
            let initial = pending.pop_back().unwrap();
            pending.push_front(initial);
        }
    }

    pub(super) unsafe fn queue_boundary(&mut self, command: Command) -> bool {
        let boundary = match command {
            Command::Open => Boundary::OpenPreview,
            Command::WindowFocus { active, .. } => Boundary::Focus(active),
            _ => unreachable!(),
        };
        let attached = self.attached.as_mut().unwrap();
        if attached.pending.len() >= 16 {
            self.error = Some("Shell input boundary queue overflow".into());
            unsafe { self.close(self.owner) };
            return false;
        }
        attached.held = true;
        attached.release_ack = None;
        if boundary == Boundary::OpenPreview {
            attached.preview_ready = false;
            attached.open_ack = None;
        }
        attached.pending.push_back((boundary, command));
        true
    }

    unsafe fn pump_boundaries(&mut self) {
        // The watch channel starts with a local status placeholder. Its ACK=0
        // cannot establish a new lease over a source that retained earlier ACKs.
        if self.closing || self.disconnected || !self.focus_initialized || self.app.is_none() {
            return;
        }
        loop {
            let attached = self.attached.as_mut().unwrap();
            let Some((boundary, _)) = attached.pending.front() else {
                break;
            };
            if !(attached.callbacks.boundary)(*boundary) {
                return;
            }
            let (_, command) = attached.pending.pop_front().unwrap();
            let opens = matches!(command, Command::Open);
            if !opens {
                attached.release_requested = true;
            }
            if !unsafe { self.send_direct(self.owner, command) } {
                return;
            }
            if opens {
                let Some(request) = (unsafe { self.next_input_fence() }) else {
                    return;
                };
                self.attached.as_mut().unwrap().open_ack = Some(request);
                if !unsafe { self.send_direct(self.owner, Command::Barrier { request }) } {
                    return;
                }
            }
        }
        let attached = self.attached.as_mut().unwrap();
        if attached
            .open_ack
            .is_some_and(|ack| self.current.input_ack >= ack)
        {
            attached.preview_ready = true;
        }
        if !attached.held || self.hover_open || self.captured_generation.is_some() {
            return;
        }
        if attached.release_requested && attached.release_ack.is_none() {
            let Some(request) = (unsafe { self.next_input_fence() }) else {
                return;
            };
            self.attached.as_mut().unwrap().release_ack = Some(request);
            if !unsafe { self.send_direct(self.owner, Command::Barrier { request }) } {
                return;
            }
        }
        let attached = self.attached.as_mut().unwrap();
        let settled = self.app.as_ref().is_some_and(|app| {
            app.info.focus_ack >= self.focus_request && !app.info.focus_transition
        });
        if attached
            .release_ack
            .is_some_and(|ack| self.current.input_ack >= ack)
            && !self.current.pointer_pressed
            && settled
        {
            attached.held = false;
            attached.release_requested = false;
            attached.release_ack = None;
            (attached.callbacks.boundary)(Boundary::Released);
        }
    }

    unsafe fn next_input_fence(&mut self) -> Option<u64> {
        let attached = self.attached.as_mut().unwrap();
        let Some(request) = attached
            .next_fence
            .max(self.current.input_ack)
            .checked_add(1)
        else {
            self.error = Some("Shell input fence exhausted".into());
            unsafe { self.close(self.owner) };
            return None;
        };
        attached.next_fence = request;
        Some(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Harness {
        state: State,
        received: mpsc::Receiver<Command>,
        ready: Rc<Cell<bool>>,
        callbacks: Rc<RefCell<Vec<Boundary>>>,
    }

    impl Harness {
        fn new() -> Self {
            let ready = Rc::new(Cell::new(false));
            let callbacks = Rc::new(RefCell::new(Vec::new()));
            let (commands, received) = mpsc::channel(64);
            let current = Arc::new(Update::default());
            let (_, updates) = watch::channel(current.clone());
            let state = State {
                attached: Some(Attached {
                    callbacks: Callbacks {
                        boundary: Box::new({
                            let ready = ready.clone();
                            let callbacks = callbacks.clone();
                            move |boundary| {
                                callbacks.borrow_mut().push(boundary);
                                ready.get()
                            }
                        }),
                        is_family: Box::new(|_| false),
                        stopped: Box::new(|reason| panic!("unexpected stop: {reason}")),
                    },
                    pending: VecDeque::new(),
                    held: false,
                    next_fence: 0,
                    release_requested: false,
                    release_ack: None,
                    preview_ready: false,
                    open_ack: None,
                }),
                app: Some(AppView::default()),
                app_display: Vec::new(),
                app_capture: None,
                local_active: false,
                focus_request: 0,
                focus_initialized: true,
                remote_focus_revision: None,
                remote_focus_ack: 0,
                last_external: HWND::default(),
                configured_dpi: 0,
                fitted_dpi: 0,
                fitted_size: [0; 2],
                commands,
                updates,
                current,
                display_bgra: Vec::new(),
                background_bgr: [0; 3],
                notification_pending: Arc::new(AtomicBool::new(false)),
                captured_generation: None,
                disconnected: false,
                closing: false,
                error: None,
                owner: HWND::default(),
                anchor: None,
                popup: None,
                popup_rect: None,
                popup_epoch: 0,
                hover_open: false,
                hover_has_frame: false,
                hover_blocked: false,
                hover_foreground: HWND::default(),
            };
            Self {
                state,
                received,
                ready,
                callbacks,
            }
        }

        fn pump(&mut self) {
            unsafe { self.state.pump_boundaries() };
        }

        fn snapshot(&mut self, ack: u64, pressed: bool) {
            self.state.current = Arc::new(Update {
                input_ack: ack,
                pointer_pressed: pressed,
                ..Default::default()
            });
        }

        fn releases(&self) -> usize {
            self.callbacks
                .borrow()
                .iter()
                .filter(|b| **b == Boundary::Released)
                .count()
        }
    }

    #[test]
    fn open_waits_for_primary_ack_and_then_source_open_fence() {
        let mut h = Harness::new();
        h.state.hover_open = true;
        unsafe { h.state.queue_boundary(Command::Open) };
        h.pump();
        assert!(h.received.try_recv().is_err());
        h.ready.set(true);
        h.pump();
        assert!(matches!(h.received.try_recv(), Ok(Command::Open)));
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::Barrier { request: 1 })
        ));
        assert!(!h.state.attached.as_ref().unwrap().preview_ready);
        h.snapshot(1, false);
        h.pump();
        assert!(h.state.attached.as_ref().unwrap().preview_ready);
        assert_eq!(h.releases(), 0);
    }

    #[test]
    fn reconnect_waits_for_real_snapshot_before_allocating_fence() {
        let mut h = Harness::new();
        h.state.app = None;
        h.state.focus_initialized = false;
        h.ready.set(true);
        h.state.hover_open = true;
        unsafe { h.state.queue_boundary(Command::Open) };
        h.pump();
        assert!(h.received.try_recv().is_err());
        assert!(h.callbacks.borrow().is_empty());
        h.state.app = Some(AppView::default());
        h.state.focus_initialized = true;
        h.snapshot(77, false);
        h.pump();
        assert!(matches!(h.received.try_recv(), Ok(Command::Open)));
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::Barrier { request: 78 })
        ));
    }

    #[test]
    fn first_app_snapshot_initializes_focus_before_an_early_hover_open() {
        let mut h = Harness::new();
        h.state.app = None;
        h.state.focus_initialized = false;
        h.state.hover_open = true;
        h.ready.set(true);
        unsafe { h.state.queue_boundary(Command::Open) };
        h.pump();
        assert!(h.received.try_recv().is_err());

        h.snapshot(73, false);
        unsafe {
            h.state.apply_app(Some(AppView {
                info: WindowInfo {
                    focus_ack: 5,
                    ..Default::default()
                },
                ..Default::default()
            }));
        }
        h.pump();
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::WindowFocus { request: 6, .. })
        ));
        assert!(matches!(h.received.try_recv(), Ok(Command::Open)));
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::Barrier { request: 74 })
        ));
        assert!(h.received.try_recv().is_err());
    }

    #[test]
    fn cancelled_queued_open_is_not_replayed_after_primary_ack() {
        let mut h = Harness::new();
        unsafe {
            h.state.queue_boundary(Command::Open);
            h.state.send(HWND::default(), Command::Blur);
        }
        h.ready.set(true);
        h.pump();
        assert!(matches!(h.received.try_recv(), Ok(Command::Blur)));
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::Barrier { request: 1 })
        ));
        assert!(h.received.try_recv().is_err());
        assert_eq!(h.releases(), 0);
        h.snapshot(1, false);
        h.pump();
        assert_eq!(h.releases(), 1);
    }

    #[test]
    fn release_requires_new_fence_and_no_owned_button_or_focus_transition() {
        let mut h = Harness::new();
        h.ready.set(true);
        h.state.focus_request = 5;
        unsafe {
            h.state.queue_boundary(Command::WindowFocus {
                active: true,
                request: 5,
            })
        };
        h.pump();
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::WindowFocus { request: 5, .. })
        ));
        assert!(matches!(
            h.received.try_recv(),
            Ok(Command::Barrier { request: 1 })
        ));
        h.pump();
        assert_eq!(h.releases(), 0);
        h.snapshot(1, false);
        h.pump();
        assert_eq!(h.releases(), 0, "fence does not settle asynchronous focus");
        h.state.app.as_mut().unwrap().info.focus_ack = 5;
        h.snapshot(1, true);
        h.pump();
        assert_eq!(h.releases(), 0);
        h.snapshot(1, false);
        h.state.app.as_mut().unwrap().info.focus_transition = true;
        h.pump();
        assert_eq!(h.releases(), 0);
        h.state.app.as_mut().unwrap().info.focus_transition = false;
        h.pump();
        h.pump();
        assert_eq!(h.releases(), 1);
        assert!(!h.state.attached.as_ref().unwrap().held);
    }

    #[test]
    fn last_snapshot_replays_focus_after_retiring_the_held_surface() {
        let mut h = Harness::new();
        h.state.captured_generation = Some(41);
        h.state.remote_focus_revision = Some(8);
        h.state.remote_focus_ack = 3;
        h.state.focus_request = 3;
        let final_info = WindowInfo {
            active: false,
            focus_revision: 10,
            focus_ack: 3,
            focus_ack_revision: 8,
            ..Default::default()
        };
        let mut observed = h.state.remote_focus_revision;
        let mut ack = 3;
        assert!(!take_remote_focus_change(
            true,
            &final_info,
            3,
            &mut ack,
            &mut observed
        ));
        assert_eq!(observed, Some(8));

        // No HWND or GUI is created. The inactive destination cannot request
        // a native foreground change: this harness owns no local APP family.
        unsafe {
            h.state.apply_attached_frame(Arc::new(Update {
                app: Some(AppView {
                    info: final_info,
                    ..Default::default()
                }),
                surface: None,
                ..Default::default()
            }));
        }
        assert_eq!(h.state.captured_generation, None);
        assert_eq!(h.state.remote_focus_revision, Some(10));
        assert!(matches!(h.received.try_recv(), Ok(Command::Blur)));
        assert!(h.received.try_recv().is_err());
    }
}
