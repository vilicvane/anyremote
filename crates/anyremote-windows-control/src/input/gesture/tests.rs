use super::*;
use std::cell::Cell;
use windows::{
    Win32::{
        Foundation::LRESULT,
        System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
    },
    core::{PCWSTR, w},
};

thread_local! {
    static RECEIVED: Cell<(u32, u32, u32)> = const { Cell::new((0, 0, 0)) };
    static CAPTURE_ON_CANCEL: Cell<isize> = const { Cell::new(0) };
}

unsafe extern "system" fn capture_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if matches!(message, WM_CANCELMODE | WM_KEYDOWN | WM_KEYUP) {
        RECEIVED.with(|received| {
            let (mut mode, mut down, mut up) = received.get();
            match message {
                WM_CANCELMODE => mode += 1,
                WM_KEYDOWN => down += 1,
                WM_KEYUP => up += 1,
                _ => unreachable!(),
            }
            received.set((mode, down, up));
        });
        if message == WM_CANCELMODE {
            let capture = CAPTURE_ON_CANCEL.replace(0);
            if capture != 0 {
                // SAFETY: This value is a hidden window on this private test thread.
                unsafe {
                    SetCapture(HWND(capture as _));
                }
            }
        }
        // Deliberately ignore cancellation, like an uncooperative drag source.
        return LRESULT(0);
    }
    // SAFETY: Ordinary native callback forwarding.
    unsafe { DefWindowProcW(hwnd, message, w, l) }
}

#[test]
fn cancellation_is_posted_once_and_capture_handoff_or_origin_loss_stays_pending() {
    std::thread::spawn(|| {
        struct PrivateDesktop {
            original: HDESK,
            private: HDESK,
        }
        impl Drop for PrivateDesktop {
            fn drop(&mut self) {
                // SAFETY: Windows and observer are dropped before this guard.
                unsafe {
                    let _ = SetThreadDesktop(self.original);
                    let _ = CloseDesktop(self.private);
                }
            }
        }
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                // SAFETY: All windows are owned by this fresh test thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        // SAFETY: Fresh thread without windows/hooks; never activate its desktop
        // or call SendInput. Host foreground and physical keys are untouched.
        let _desktop = unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteGestureTest-{}-{}",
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
            PrivateDesktop { original, private }
        };
        let tracker = WindowTracker::new().unwrap();
        let class = WNDCLASSW {
            lpfnWndProc: Some(capture_proc),
            lpszClassName: w!("AnyRemote.Gesture.Capture.Test"),
            ..Default::default()
        };
        // SAFETY: Static class/callback and thread-owned hidden windows.
        unsafe {
            assert_ne!(RegisterClassW(&class), 0);
        }
        let create = |parent| {
            Window(unsafe {
                // SAFETY: The registered callback lives for all test windows.
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    100,
                    100,
                    parent,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        };
        let source = create(None);
        let retained = PointerOrigin::new(tracker.track(source.0).unwrap()).unwrap();
        let first = create(Some(HWND_MESSAGE));
        let second = create(Some(HWND_MESSAGE));
        // Simulate capture becoming visible during the original-window
        // precaution. The actual capture must still get its own WM_CANCELMODE.
        CAPTURE_ON_CANCEL.set(first.0.0 as isize);
        let mut gesture = DesktopGesture::default();
        // Fill the routing budget with actual prepared origins, as repeated
        // chorded clicks can do while another button keeps the gesture alive.
        // Cleanup must still bind its reserved capture and send cancellation.
        while gesture.reserve_identity(1).is_ok() {
            drop(
                gesture
                    .origin(retained.window().clone(), source.0, 1)
                    .unwrap(),
            );
        }
        assert!(matches!(
            gesture.origin(retained.window().clone(), source.0, 1),
            Err(Error::InvalidTarget(_))
        ));
        let origins = std::slice::from_ref(&retained);
        assert!(matches!(
            gesture.cancel(origins),
            Err(Error::CleanupPending)
        ));
        let drain = || {
            let mut message = MSG::default();
            // SAFETY: Only dispatch this private thread's owned window messages.
            unsafe {
                for _ in 0..32 {
                    if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        break;
                    }
                    DispatchMessageW(&message);
                }
            }
        };
        drain();
        assert_eq!(RECEIVED.with(Cell::get), (2, 1, 1));
        for _ in 0..3 {
            assert!(matches!(
                gesture.cancel(origins),
                Err(Error::CleanupPending)
            ));
            drain();
        }
        assert_eq!(RECEIVED.with(Cell::get), (2, 1, 1));
        // A different capture owner on the same exact thread is observed but
        // never receives replayed cancellation from this gesture.
        // SAFETY: Capture changes only this test thread's private desktop.
        unsafe {
            SetCapture(second.0);
        }
        drop(source);
        drop(tracker);
        assert!(matches!(
            gesture.cancel(origins),
            Err(Error::CleanupPending)
        ));
        drain();
        assert_eq!(RECEIVED.with(Cell::get), (2, 1, 1));
        assert_eq!(retained.capture().unwrap(), Some(second.0));
        // SAFETY: End only the capture owned by this test thread.
        unsafe {
            ReleaseCapture().unwrap();
        }
        gesture.cancel(origins).unwrap();
        drop(gesture);
        drop(retained);
        drop(second);
        drop(first);
        // SAFETY: No windows of the test class remain.
        unsafe {
            UnregisterClassW(class.lpszClassName, None).unwrap();
        }
    })
    .join()
    .expect("isolated cancellation test panicked");
}
