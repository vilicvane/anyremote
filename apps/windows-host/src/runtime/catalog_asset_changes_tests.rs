use super::*;
use anyremote_windows_control::WindowTracker;
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::WAIT_FAILED,
        UI::{Accessibility::NotifyWinEvent, WindowsAndMessaging::*},
    },
    core::w,
};

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: only a hidden own-process HWND, no input/taskbar mutation.
        Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("catalog asset event test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                120,
                90,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: exact hidden window is destroyed on its creating thread.
        unsafe {
            DestroyWindow(self.0).unwrap();
        }
    }
}

fn pump() {
    let deadline = Instant::now() + Duration::from_millis(80);
    while Instant::now() < deadline {
        // SAFETY: pump only this test thread's queue for out-of-context hooks.
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            assert_ne!(
                MsgWaitForMultipleObjectsEx(None, remaining, QS_ALLINPUT, MWMO_INPUTAVAILABLE),
                WAIT_FAILED
            );
        }
    }
}

#[test]
fn native_progress_hints_are_filtered_coalesced_and_drained() {
    let window = Window::new();
    let foreign = Window::new();
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let mut changes = Changes::new().unwrap();
    changes.replace([&target]).unwrap();
    // SAFETY: notifications concern only these owned hidden windows.
    unsafe {
        NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, foreign.0, OBJID_WINDOW.0, 0);
        NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, window.0, OBJID_CLIENT.0, 0);
        NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, window.0, OBJID_WINDOW.0, 1);
        NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, window.0, OBJID_WINDOW.0, 0);
    }
    pump();
    assert!(changes.drain().is_empty());
    for _ in 0..100 {
        // SAFETY: own-window hint, no UI/input mutation or foreign target.
        unsafe {
            NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, window.0, OBJID_WINDOW.0, 0);
        }
    }
    pump();
    changes.replace([&target]).unwrap();
    assert_eq!(changes.drain(), vec![target.id().value()]);
    assert!(changes.drain().is_empty());
    changes.replace(std::iter::empty()).unwrap();
    // SAFETY: same own-window hint after explicitly removing its registration.
    unsafe {
        NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, window.0, OBJID_WINDOW.0, 0);
    }
    pump();
    assert!(changes.drain().is_empty());
}

#[test]
fn replacement_lifetime_and_failed_registry_do_not_keep_old_hints() {
    let window = Window::new();
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let mut changes = Changes::new().unwrap();
    changes.replace([&target]).unwrap();
    // SAFETY: own hidden window notification, never an input operation.
    unsafe {
        NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, window.0, OBJID_WINDOW.0, 0);
    }
    pump();
    let successor_tracker = WindowTracker::new().unwrap();
    let successor = successor_tracker.track(window.0).unwrap();
    assert_ne!(target.id(), successor.id());
    changes.replace([&successor]).unwrap();
    assert!(
        changes.drain().is_empty(),
        "raw HWND alone cannot inherit a hint"
    );
    drop(successor_tracker);
    assert!(changes.replace([&successor]).is_err());
    assert!(changes.state.borrow().roots.is_empty());
    drop(changes);
    assert!(
        Changes::new().is_ok(),
        "owned hook is removed on this same thread"
    );
}
