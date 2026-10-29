use super::*;
use crate::WindowTracker;
use std::{cell::RefCell, sync::Condvar, time::Duration};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::{
            StationsAndDesktops::*,
            Threading::{
                CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
            },
        },
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

struct PrivateDesktop {
    original: HDESK,
    private: HDESK,
}

impl PrivateDesktop {
    fn new() -> Self {
        // SAFETY: A fresh test thread has no windows or hooks. The new desktop
        // is never activated, and these tests never inject keyboard/mouse input.
        unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteModeCompletion-{}-{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let private = CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x10000000,
                None,
            )
            .unwrap();
            SetThreadDesktop(private).unwrap();
            Self { original, private }
        }
    }
}

impl Drop for PrivateDesktop {
    fn drop(&mut self) {
        // SAFETY: Native windows, callback requests and observer have ended.
        unsafe {
            let _ = SetThreadDesktop(self.original);
            let _ = CloseDesktop(self.private);
        }
    }
}

#[derive(Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Gate {
    fn receive(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        // A failed assertion on the sending thread cannot strand this helper.
        let _ = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(3), |state| !state.1)
            .unwrap();
    }

    fn wait_received(&self) {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(3), |state| !state.0)
            .unwrap();
        assert!(state.0, "target did not enter WM_CANCELMODE");
    }

    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

thread_local! {
    static GATE: RefCell<Option<Arc<Gate>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_CANCELMODE {
        // SAFETY: Release only capture held by this private thread's own window.
        unsafe {
            if GetCapture() == hwnd {
                ReleaseCapture().unwrap();
            }
        }
        let gate = GATE.with(|gate| gate.borrow().clone());
        if let Some(gate) = gate {
            gate.receive();
        }
        return LRESULT(0);
    }
    // SAFETY: Forwards ordinary messages for this hidden private test window.
    unsafe { DefWindowProcW(hwnd, message, w, l) }
}

struct DelayedWindow {
    hwnd: HWND,
    thread: u32,
    gate: Arc<Gate>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl DelayedWindow {
    fn new(desktop: &PrivateDesktop, capture_on_start: bool) -> Self {
        let private = desktop.private.0 as usize;
        let gate = Arc::new(Gate::default());
        let worker_gate = gate.clone();
        let (ready, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            // SAFETY: Fresh thread joins the retained, never-activated desktop.
            let thread = unsafe {
                SetThreadDesktop(HDESK(private as _)).unwrap();
                GetCurrentThreadId()
            };
            let class_name: Vec<_> = format!("AnyRemote.ModeCompletion.{thread}")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            GATE.with(|gate| gate.replace(Some(worker_gate)));
            // SAFETY: The class and hidden window belong only to this thread;
            // the static callback and class-name storage outlive the window.
            unsafe {
                assert_ne!(RegisterClassW(&class), 0);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    10,
                    10,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                if capture_on_start {
                    SetCapture(hwnd);
                    assert_eq!(GetCapture(), hwnd);
                }
                ready.send((hwnd.0 as usize, thread)).unwrap();
                let mut message = MSG::default();
                loop {
                    let result = GetMessageW(&mut message, None, 0, 0).0;
                    assert!(result >= 0);
                    if result == 0 {
                        break;
                    }
                    DispatchMessageW(&message);
                }
                DestroyWindow(hwnd).unwrap();
                UnregisterClassW(class.lpszClassName, None).unwrap();
            }
            GATE.with(|gate| gate.take());
        });
        let (hwnd, thread) = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        Self {
            hwnd: HWND(hwnd as _),
            thread,
            gate,
            worker: Some(worker),
        }
    }
}

impl Drop for DelayedWindow {
    fn drop(&mut self) {
        self.gate.release();
        // SAFETY: This exact owned helper thread remains live until joined.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn pump() {
    // SAFETY: Only this fresh private-desktop test thread's queue is inspected.
    unsafe {
        let mut message = MSG::default();
        for _ in 0..32 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
}

fn wait_completed(request: &ModeRequest) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !request.completed() && std::time::Instant::now() < deadline {
        pump();
        if !request.completed() {
            // SAFETY: A bounded wait on this private test thread's own messages.
            unsafe { MsgWaitForMultipleObjectsEx(None, 20, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
        }
    }
    assert!(request.completed(), "native callback was not dispatched");
}

struct Watchdog {
    event: HANDLE,
    cancel: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn new() -> Self {
        // SAFETY: This test owns the unnamed manual-reset event until its worker joins.
        let event = unsafe { CreateEventW(None, true, false, None) }.unwrap();
        let raw = event.0 as usize;
        let (cancel, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            if matches!(
                receiver.recv_timeout(Duration::from_secs(3)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                // SAFETY: The owner keeps this event live until this thread joins.
                unsafe { SetEvent(HANDLE(raw as _)) }.unwrap();
            }
        });
        Self {
            event,
            cancel,
            worker: Some(worker),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        self.worker.take().unwrap().join().unwrap();
        // SAFETY: No thread or native wait can still use this owned handle.
        unsafe { CloseHandle(self.event) }.unwrap();
    }
}

#[test]
fn gesture_completion_wakes_infinite_native_wait_with_retained_tracker() {
    for capture_on_start in [true, false] {
        std::thread::spawn(move || {
            let desktop = PrivateDesktop::new();
            let target = DelayedWindow::new(&desktop, capture_on_start);
            let tracker = WindowTracker::new().unwrap();
            let origin = PointerOrigin::new(tracker.track(target.hwnd).unwrap()).unwrap();
            let mut gesture = super::super::gesture::DesktopGesture::default();
            assert!(matches!(
                gesture.cancel(std::slice::from_ref(&origin)),
                Err(Error::CleanupPending)
            ));
            target.gate.wait_received();
            pump();
            assert!(origin.capture().unwrap().is_none());
            assert!(matches!(
                gesture.cancel(std::slice::from_ref(&origin)),
                Err(Error::CleanupPending)
            ));
            // Consume existing observation hints before the native reply. This
            // wait must not depend on a periodic cleanup retry or the watchdog.
            // SAFETY: The tracker remains alive and this is its only event waiter.
            while unsafe { WaitForSingleObject(tracker.change_event(), 0) } == WAIT_OBJECT_0 {}
            let before = tracker.revision();
            let watchdog = Watchdog::new();
            let events = [watchdog.event, tracker.change_event()];
            target.gate.release();
            let mut wakes = 0;
            loop {
                // SAFETY: Both event owners outlive this wait; only this private
                // sender thread's messages are eligible. There is no timeout poll.
                let result = unsafe {
                    MsgWaitForMultipleObjectsEx(
                        Some(&events),
                        INFINITE,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    )
                };
                assert_ne!(
                    result, WAIT_OBJECT_0,
                    "native callback did not wake cleanup"
                );
                assert!(result.0 == WAIT_OBJECT_0.0 + 1 || result.0 == WAIT_OBJECT_0.0 + 2);
                wakes += 1;
                assert!(wakes <= 64, "native wait spun without completing cleanup");
                pump();
                match gesture.cancel(std::slice::from_ref(&origin)) {
                    Ok(()) => {
                        if !capture_on_start {
                            // The source precaution has no capture-end event.
                            // Its callback must signal the advertised tracker
                            // event as well as completing during the message pump.
                            assert_eq!(
                                // SAFETY: The tracker is live and this is its only waiter.
                                unsafe { WaitForSingleObject(tracker.change_event(), 0) },
                                WAIT_OBJECT_0
                            );
                        }
                        break;
                    }
                    Err(Error::CleanupPending) => {}
                    Err(error) => panic!("unexpected cleanup error: {error}"),
                }
            }
            assert!(tracker.revision() > before);
        })
        .join()
        .unwrap();
    }
}

#[test]
fn native_completion_waits_for_target_and_survives_tracker_retirement() {
    std::thread::spawn(|| {
        let desktop = PrivateDesktop::new();
        let target = DelayedWindow::new(&desktop, false);
        let tracker = WindowTracker::new().unwrap();
        let origin = PointerOrigin::new(tracker.track(target.hwnd).unwrap()).unwrap();
        let request = ModeRequest::send(&origin, target.hwnd).unwrap();
        let retained = request.clone();
        drop(request);
        target.gate.wait_received();
        pump();
        assert!(!retained.completed());
        std::thread::sleep(Duration::from_millis(300));
        pump();
        assert!(
            !retained.completed(),
            "admission/elapsed time is not completion"
        );
        drop(origin);
        drop(tracker);
        target.gate.release();
        // A retired tracker has no supported borrowed change-event handle.
        // This lifecycle case explicitly pumps/retries; the test above proves
        // the retained tracker's event-driven, untimed wait contract separately.
        wait_completed(&retained);
        let cookie = retained.0.cookie;
        drop(retained);
        assert!(!callbacks().lock().unwrap().contains_key(&cookie));
    })
    .join()
    .unwrap();
}

#[test]
fn dropped_request_removes_entry_and_late_callback_cannot_complete_a_new_request() {
    std::thread::spawn(|| {
        let desktop = PrivateDesktop::new();
        let target = DelayedWindow::new(&desktop, false);
        let tracker = WindowTracker::new().unwrap();
        let origin = PointerOrigin::new(tracker.track(target.hwnd).unwrap()).unwrap();
        let first = ModeRequest::send(&origin, target.hwnd).unwrap();
        target.gate.wait_received();
        let old_cookie = first.0.cookie;
        drop(first);
        assert!(!callbacks().lock().unwrap().contains_key(&old_cookie));
        let next = ModeRequest::send(&origin, target.hwnd).unwrap();
        assert_ne!(old_cookie, next.0.cookie);
        // SAFETY: Exercise the callback with a retired opaque cookie; it must
        // never dereference it or touch the newer pending completion.
        unsafe { completed(target.hwnd, WM_CANCELMODE, old_cookie, LRESULT(0)) };
        assert!(!next.completed());
        target.gate.release();
        wait_completed(&next);
        let cookie = next.0.cookie;
        drop(next);
        assert!(!callbacks().lock().unwrap().contains_key(&cookie));
    })
    .join()
    .unwrap();
}

#[test]
fn rejected_send_reports_native_error_and_reclaims_its_callback_entry() {
    std::thread::spawn(|| {
        let desktop = PrivateDesktop::new();
        let target = DelayedWindow::new(&desktop, false);
        let tracker = WindowTracker::new().unwrap();
        let origin = PointerOrigin::new(tracker.track(target.hwnd).unwrap()).unwrap();
        assert!(matches!(
            ModeRequest::send(&origin, HWND::default()),
            Err(Error::Native { .. })
        ));
        // Inspect only this test's unique origin. Other tests may concurrently
        // retain callbacks; never drop an upgraded completion under the map lock.
        let pending = callbacks()
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            pending
                .into_iter()
                .filter_map(|weak| weak.upgrade())
                .all(|completion| completion.origin.window().id() != origin.window().id())
        );
    })
    .join()
    .unwrap();
}

#[test]
fn gesture_waits_for_native_return_after_capture_clears_or_without_initial_capture() {
    for capture_on_start in [true, false] {
        std::thread::spawn(move || {
            let desktop = PrivateDesktop::new();
            let target = DelayedWindow::new(&desktop, capture_on_start);
            let tracker = WindowTracker::new().unwrap();
            let origin = PointerOrigin::new(tracker.track(target.hwnd).unwrap()).unwrap();
            let mut gesture = super::super::gesture::DesktopGesture::default();
            assert!(matches!(
                gesture.cancel(std::slice::from_ref(&origin)),
                Err(Error::CleanupPending)
            ));
            target.gate.wait_received();
            assert!(origin.capture().unwrap().is_none());
            pump();
            // The ordinary capture is already gone, but its WM_CANCELMODE (or
            // the source precaution with no initial capture) is still executing.
            // A clear GUI capture alone must not admit the owned cleanup UP.
            assert!(matches!(
                gesture.cancel(std::slice::from_ref(&origin)),
                Err(Error::CleanupPending)
            ));
            target.gate.release();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                pump();
                match gesture.cancel(std::slice::from_ref(&origin)) {
                    Ok(()) => break,
                    Err(Error::CleanupPending) => {}
                    Err(error) => panic!("unexpected cleanup error: {error}"),
                }
                assert!(std::time::Instant::now() < deadline);
                // SAFETY: Bounded callback wait on this private sender thread.
                unsafe { MsgWaitForMultipleObjectsEx(None, 20, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            }
        })
        .join()
        .unwrap();
    }
}
