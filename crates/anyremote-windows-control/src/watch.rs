//! A message thread for change notifications and shared input invalidation.

use crate::{
    Error,
    window::{OwnedHandle, Shared},
};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use windows::Win32::{
    Foundation::{HWND, RECT, WAIT_OBJECT_0},
    System::{
        StationsAndDesktops::SetThreadDesktop,
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};

thread_local! {
    static CONTEXT: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    static LOCATION_FILTER: RefCell<LocationFilter> = RefCell::new(LocationFilter::default());
}

#[derive(Default)]
struct LocationFilter {
    layered_rects: HashMap<usize, [i32; 4]>,
}

impl LocationFilter {
    /// Suppresses zero-movement `EVENT_OBJECT_LOCATIONCHANGE` fired by Windows
    /// `UpdateLayeredWindow` pixel repaints on stationary `WS_EX_LAYERED`
    /// windows (such as Qt5/WeChat animated sticker suggestion popups).
    ///
    /// Non-layered windows always pass through (preserving ABA invalidation),
    /// real moves/resizes on layered windows always pass through, and lifecycle
    /// transitions evict cached rectangles so reused HWNDs are never stale.
    fn should_emit(
        &mut self,
        event: u32,
        hwnd: usize,
        is_layered: impl FnOnce() -> bool,
        rect: impl FnOnce() -> Option<[i32; 4]>,
    ) -> bool {
        if hwnd == 0 {
            return true;
        }
        if matches!(
            event,
            EVENT_OBJECT_DESTROY
                | EVENT_OBJECT_HIDE
                | EVENT_OBJECT_CREATE
                | EVENT_OBJECT_SHOW
                | EVENT_SYSTEM_MOVESIZEEND
        ) {
            self.layered_rects.remove(&hwnd);
            return true;
        }
        if event != EVENT_OBJECT_LOCATIONCHANGE {
            return true;
        }
        if !is_layered() {
            self.layered_rects.remove(&hwnd);
            return true;
        }
        let Some(current) = rect() else {
            self.layered_rects.remove(&hwnd);
            return true;
        };
        if self.layered_rects.get(&hwnd).copied() == Some(current) {
            return false;
        }
        if self.layered_rects.len() >= 1024 {
            self.layered_rects.clear();
        }
        self.layered_rects.insert(hwnd, current);
        true
    }

    fn clear(&mut self) {
        self.layered_rects.clear();
    }
}

fn is_layered_window(hwnd: HWND) -> bool {
    // SAFETY: Read-only extended style query on a raw HWND; sends no messages.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (ex_style & WS_EX_LAYERED.0) != 0
}

fn physical_window_rect(hwnd: HWND) -> Option<[i32; 4]> {
    let mut rect = RECT::default();
    // SAFETY: Read-only kernel rect query on a PMv2 observer thread; sends no messages.
    unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .map(|()| [rect.left, rect.top, rect.right, rect.bottom])
}

/// Suppresses WinEvents from untracked invisible background windows (e.g.
/// hidden COM/helper/message windows) that cannot affect visible desktop
/// observation, while always forwarding visibility-entry, focus/foreground,
/// desktop-switch, and already-tracked window lifecycle events.
fn should_emit_for_window(
    event: u32,
    is_visible: impl FnOnce() -> bool,
    is_tracked: impl FnOnce() -> bool,
) -> bool {
    if matches!(
        event,
        EVENT_OBJECT_SHOW
            | EVENT_OBJECT_UNCLOAKED
            | EVENT_OBJECT_FOCUS
            | EVENT_SYSTEM_FOREGROUND
            | EVENT_SYSTEM_DESKTOPSWITCH
            | EVENT_SYSTEM_MINIMIZEEND
            | EVENT_SYSTEM_MOVESIZEEND
    ) {
        return true;
    }
    is_visible() || is_tracked()
}

unsafe extern "system" fn event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    thread: u32,
    time: u32,
) {
    // Clone and release the TLS borrow before touching shared state. The callback
    // invokes no application callbacks and sends no window messages.
    let shared = CONTEXT.with(|context| context.borrow().clone());
    if let Some(shared) = shared {
        let hint = crate::input::system_drag::witness::Event {
            kind: event,
            hwnd: hwnd.0 as usize,
            object,
            child,
            thread,
            time,
        };
        let drag = shared.drag.record(hint);
        let visual = shared.drag_visual.record(hint);
        if let Some((target, global)) = event_scope(event, hwnd.0 as usize, object, child) {
            let relevant = global
                || target == 0
                || should_emit_for_window(
                    event,
                    // SAFETY: read-only kernel visibility flag query; sends no messages.
                    || unsafe { IsWindowVisible(hwnd).as_bool() },
                    || shared.has_tracked(target),
                );
            let emit = relevant
                && (global
                    || LOCATION_FILTER.with(|filter| {
                        filter.borrow_mut().should_emit(
                            event,
                            target,
                            || is_layered_window(hwnd),
                            || physical_window_rect(hwnd),
                        )
                    }));
            if emit {
                shared.observe_event(target, global, event);
            } else if drag || visual {
                shared.observe(0, false);
            }
        } else if drag || visual {
            // Advance the consumable observer revision without touching any
            // window's input/layout revision. Reading/defer never self-wakes.
            shared.observe(0, false);
        }
    }
}

unsafe extern "system" fn submitted_start<const VISUAL: bool>(
    hook: HWINEVENTHOOK,
    kind: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    thread: u32,
    time: u32,
) {
    let shared = CONTEXT.with(|context| context.borrow().clone());
    if let Some(shared) = shared {
        let event = crate::input::system_drag::witness::Event {
            kind,
            hwnd: hwnd.0 as usize,
            object,
            child,
            thread,
            time,
        };
        let registry = if VISUAL {
            &shared.drag_visual
        } else {
            &shared.drag
        };
        if registry.confirm_start(hook, event) {
            shared.observe(0, false);
        }
    }
}

pub(crate) fn event_scope(
    event: u32,
    hwnd: usize,
    object: i32,
    child: i32,
) -> Option<(usize, bool)> {
    if matches!(
        event,
        EVENT_OBJECT_DRAGSTART
            | EVENT_OBJECT_DRAGENTER
            | EVENT_OBJECT_DRAGLEAVE
            | EVENT_OBJECT_DRAGCANCEL
            | EVENT_OBJECT_DRAGCOMPLETE
            | EVENT_OBJECT_DRAGDROPPED
    ) {
        // Only an armed witness consumes drag lifecycle hints. An accessible
        // object's drag state does not itself change the captured image layout.
        return None;
    }
    if matches!(
        event,
        EVENT_SYSTEM_CAPTURESTART
            | EVENT_SYSTEM_CAPTUREEND
            | EVENT_SYSTEM_MENUSTART
            | EVENT_SYSTEM_MENUEND
            | EVENT_SYSTEM_MENUPOPUPSTART
            | EVENT_SYSTEM_MENUPOPUPEND
    ) {
        // Capture/menu mode changes are discovery hints, not new geometry.
        // Pointer delivery checks native capture ownership live; do not expire
        // the frame supporting a gesture merely because it started capture.
        return Some((0, false));
    }
    let global = matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_DESKTOPSWITCH);
    if global || (object == OBJID_WINDOW.0 && child == 0 && hwnd != 0) {
        Some((hwnd, global))
    } else {
        None
    }
}

struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    fn install() -> Result<Self, Error> {
        let mut hooks = Self(Vec::new());
        for kind in [
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_PARENTCHANGE,
            EVENT_OBJECT_CLOAKED,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_FOCUS,
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_CAPTURESTART,
            EVENT_SYSTEM_CAPTUREEND,
            EVENT_SYSTEM_MENUSTART,
            EVENT_SYSTEM_MENUEND,
            EVENT_SYSTEM_MENUPOPUPSTART,
            EVENT_SYSTEM_MENUPOPUPEND,
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MOVESIZESTART,
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_OBJECT_DRAGSTART,
            EVENT_OBJECT_DRAGENTER,
            EVENT_OBJECT_DRAGLEAVE,
            EVENT_OBJECT_DRAGCANCEL,
            EVENT_OBJECT_DRAGCOMPLETE,
            EVENT_OBJECT_DRAGDROPPED,
        ] {
            // SAFETY: Callback is static, executes on this message thread and has
            // TLS state installed until after all hooks have been removed.
            let hook = unsafe {
                SetWinEventHook(kind, kind, None, Some(event), 0, 0, WINEVENT_OUTOFCONTEXT)
            };
            if hook.0.is_null() {
                return Err(Error::native(
                    "register window event observer",
                    windows::core::Error::from_thread(),
                ));
            }
            hooks.0.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            // SAFETY: The hook was installed by this same thread and is removed once.
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

pub(crate) struct Observer {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

struct Exit(Arc<Shared>);
impl Drop for Exit {
    fn drop(&mut self) {
        self.0.finish(thread::panicking());
    }
}

impl Observer {
    pub(crate) fn start(shared: Arc<Shared>) -> Result<Self, Error> {
        // SAFETY: Creates an unnamed manual-reset event owned by the wrapper.
        let stop = Arc::new(OwnedHandle(
            unsafe { CreateEventW(None, true, false, None) }
                .map_err(|e| Error::native("create observer stop event", e))?,
        ));
        let thread_stop = stop.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("anyremote-window-events".into())
            .spawn(move || {
                let _exit = Exit(shared.clone());
                // SAFETY: This fresh thread has no UI objects or hooks yet. Shared
                // retains the opened caller desktop until after this thread exits.
                if let Err(error) = unsafe { SetThreadDesktop(shared.desktop.0) } {
                    let _ = ready.send(Err(Error::native("attach observer desktop", error)));
                    return;
                }
                // SAFETY: Sets only this dedicated observer thread's DPI context
                // so `GetWindowRect` returns physical screen coordinates.
                let _ = unsafe {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                };
                CONTEXT.with(|context| context.replace(Some(shared.clone())));
                LOCATION_FILTER.with(|filter| filter.borrow_mut().clear());
                let mut initial_message = MSG::default();
                // SAFETY: The writable MSG is valid. This creates the thread queue
                // before initialization is acknowledged and leaves queued messages intact.
                let _ = unsafe { PeekMessageW(&mut initial_message, None, 0, 0, PM_NOREMOVE) };
                let hooks = match Hooks::install() {
                    Ok(hooks) => hooks,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        CONTEXT.with(|context| context.replace(None));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    use crate::input::system_drag::witness::after_submit::Subscription;
                    let mut input = Subscription::default();
                    let mut visual = Subscription::default();
                    'messages: loop {
                        // SAFETY: The retained stop event is live. The message wake
                        // keeps WinEvent delivery active without polling timers.
                        let wake = unsafe {
                            MsgWaitForMultipleObjectsEx(
                                Some(&[thread_stop.0, shared.submitted_hooks_changed.0]),
                                INFINITE,
                                QS_ALLINPUT,
                                MWMO_INPUTAVAILABLE,
                            )
                        };
                        if wake == WAIT_OBJECT_0 {
                            break;
                        }
                        if wake.0 == WAIT_OBJECT_0.0 + 1 {
                            input.refresh(&shared.drag, Some(submitted_start::<false>));
                            visual.refresh(&shared.drag_visual, Some(submitted_start::<true>));
                            continue;
                        }
                        if wake.0 != WAIT_OBJECT_0.0 + 2 {
                            shared.finish(true);
                            break;
                        }
                        let mut message = MSG::default();
                        // SAFETY: message is a valid writable MSG for this thread's queue.
                        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool()
                        {
                            // SAFETY: Event remains owned by thread_stop throughout the loop.
                            if unsafe { WaitForSingleObject(thread_stop.0, 0) } == WAIT_OBJECT_0 {
                                break 'messages;
                            }
                            if message.message == WM_QUIT {
                                break 'messages;
                            }
                            // SAFETY: Dispatches a message taken from this thread's queue.
                            unsafe {
                                DispatchMessageW(&message);
                            }
                        }
                    }
                }
                drop(hooks);
                LOCATION_FILTER.with(|filter| filter.borrow_mut().clear());
                CONTEXT.with(|context| context.replace(None));
            })
            .map_err(|e| Error::io("spawn window observer", e))?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
            }),
            result => {
                // SAFETY: stop is still a live owned event even if initialization failed.
                unsafe {
                    let _ = SetEvent(stop.0);
                }
                let _ = thread.join();
                match result {
                    Ok(Err(error)) => Err(error),
                    _ => Err(Error::ObservationLost),
                }
            }
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // SAFETY: The stop event remains live until after joining the worker.
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untracked_invisible_window_noise_is_suppressed_while_lifecycle_transitions_pass() {
        for noise in [
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_STATECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_REORDER,
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_CLOAKED,
        ] {
            assert!(
                !should_emit_for_window(noise, || false, || false),
                "untracked invisible window event {noise:#x} should be dropped"
            );
            assert!(
                should_emit_for_window(noise, || true, || false),
                "visible window event {noise:#x} must pass"
            );
            assert!(
                should_emit_for_window(noise, || false, || true),
                "already-tracked hidden window event {noise:#x} must pass"
            );
        }

        for always in [
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_UNCLOAKED,
            EVENT_OBJECT_FOCUS,
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_MOVESIZEEND,
        ] {
            assert!(
                should_emit_for_window(always, || false, || false),
                "visibility/focus transition {always:#x} must always pass"
            );
        }
    }

    #[test]
    fn location_filter_suppresses_stationary_layered_repaints_only() {
        let mut filter = LocationFilter::default();
        let rect_a = [100, 200, 350, 320];
        let rect_b = [101, 200, 351, 320];

        // First layered location event passes through and caches rect_a.
        assert!(filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_a)));
        // Repeated UpdateLayeredWindow repaints at identical physical rect are suppressed.
        assert!(!filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_a)));
        assert!(!filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_a)));
        // A real 1px move passes through immediately and updates the cached rect.
        assert!(filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_b)));
        assert!(!filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_b)));

        // Lifecycle transitions evict cached rect so reopening/reusing the HWND is observed.
        assert!(filter.should_emit(EVENT_OBJECT_HIDE, 42, || true, || Some(rect_b)));
        assert!(filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 42, || true, || Some(rect_b)));

        // Non-layered windows ALWAYS pass through (preserving rapid A->B->A invalidation).
        assert!(filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 99, || false, || Some(rect_a)));
        assert!(filter.should_emit(EVENT_OBJECT_LOCATIONCHANGE, 99, || false, || Some(rect_a)));
    }

    #[test]
    fn update_layered_window_repaints_do_not_advance_tracker_or_input_revision() {
        use crate::WindowTracker;
        use std::time::{Duration, Instant};
        use windows::{
            Win32::{
                Foundation::{COLORREF, POINT, SIZE},
                Graphics::Gdi::{
                    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, CreateCompatibleBitmap,
                    CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC,
                    SelectObject,
                },
            },
            core::w,
        };

        let tracker = WindowTracker::new().expect("create window tracker");
        // SAFETY: sets thread DPI awareness to PMv2 for the duration of this test; restored by DpiGuard.
        let prev_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        struct DpiGuard(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
        impl Drop for DpiGuard {
            fn drop(&mut self) {
                if !self.0.0.is_null() {
                    // SAFETY: restores the thread's original DPI awareness context saved above.
                    unsafe {
                        let _ = SetThreadDpiAwarenessContext(self.0);
                    }
                }
            }
        }
        let _dpi_guard = DpiGuard(prev_dpi);

        // SAFETY: Private offscreen layered window destroyed before returning.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                -12000,
                -12000,
                32,
                32,
                None,
                None,
                None,
                None,
            )
            .expect("create layered test window")
        };

        struct Guard(HWND);
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: destroys the private offscreen test window created above.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _guard = Guard(hwnd);

        let target = tracker.track(hwnd).expect("track layered window");

        // SAFETY: draws a 32x32 layered bitmap into the private offscreen test HWND and releases all GDI handles.
        let paint_at = |x: i32, y: i32| unsafe {
            let sdc = GetDC(None);
            let mdc = CreateCompatibleDC(Some(sdc));
            let bmp = CreateCompatibleBitmap(sdc, 32, 32);
            let old = SelectObject(mdc, HGDIOBJ(bmp.0));
            let dst = POINT { x, y };
            let size = SIZE { cx: 32, cy: 32 };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                Some(sdc),
                Some(&dst),
                Some(&size),
                Some(mdc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .expect("UpdateLayeredWindow");
            let _ = SelectObject(mdc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(mdc);
            let _ = ReleaseDC(None, sdc);
        };

        // Initial paint primes the observer thread's cached physical rect.
        paint_at(-12000, -12000);
        std::thread::sleep(Duration::from_millis(80));
        let settled = target.snapshot_settled().expect("initial settled snapshot");

        // 20 consecutive stationary UpdateLayeredWindow animation frames must
        // NOT advance this window's `input_revision` or break `snapshot()`.
        for _ in 0..20 {
            paint_at(-12000, -12000);
        }
        std::thread::sleep(Duration::from_millis(80));
        let after_anim = target.snapshot().expect("snapshot after animation");
        assert_eq!(
            after_anim.input_revision, settled.input_revision,
            "stationary UpdateLayeredWindow repaints must not advance input_revision"
        );

        // A real move MUST still advance input_revision promptly.
        paint_at(-11990, -12000);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut moved_seen = false;
        while Instant::now() < deadline {
            if let Ok(snap) = target.snapshot()
                && snap.input_revision > settled.input_revision
                && snap.window.left == -11990
            {
                moved_seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            moved_seen,
            "real layered window move must still advance input_revision"
        );
    }
}
