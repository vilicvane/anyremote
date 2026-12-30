use super::*;

fn snapshot() -> DisplaySnapshot {
    crate::display::test_snapshot()
}

#[test]
fn display_mapping_rejects_old_revision_or_changed_physical_geometry() {
    let current = snapshot();
    let point = ScreenPoint { x: -100, y: 10 };
    assert!(validate_geometry(&current, &current, point).is_ok());
    let mut old = current.clone();
    old.revision -= 1;
    assert!(matches!(
        validate_geometry(&old, &current, point),
        Err(Error::StaleGeometry)
    ));
    old = current.clone();
    old.bounds.left += 1;
    assert!(matches!(
        validate_geometry(&old, &current, point),
        Err(Error::StaleGeometry)
    ));
}

#[test]
fn selected_monitor_rejects_other_monitors_and_half_open_edges() {
    let current = snapshot();
    for point in [
        ScreenPoint { x: 0, y: 0 },
        ScreenPoint { x: -1, y: 1080 },
        ScreenPoint { x: -1921, y: 0 },
    ] {
        assert!(matches!(
            validate_geometry(&current, &current, point),
            Err(Error::OutsideTarget)
        ));
    }
    assert!(validate_geometry(&current, &current, ScreenPoint { x: -1920, y: 0 }).is_ok());
    assert!(validate_geometry(&current, &current, ScreenPoint { x: -1, y: 1079 }).is_ok());
}

#[test]
fn desktop_pointer_uses_virtual_screen_coordinates_and_original_pixel_precision() {
    let current = snapshot();
    let input = motion(&current, ScreenPoint { x: -1920, y: 0 }).unwrap();
    assert_eq!(input.dx, normalize(-1920, -1920, 3840).unwrap());
    assert!(input.dwFlags.contains(MOUSEEVENTF_VIRTUALDESK));
    assert!(input.dwFlags.contains(MOUSEEVENTF_ABSOLUTE));
    assert_eq!(input.mouseData, 0);
}

#[test]
fn cleanup_tracks_capture_handoff_without_a_later_pointer_event() {
    std::thread::spawn(|| {
        use windows::{
            Win32::{
                Foundation::{LPARAM, LRESULT, WPARAM},
                System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
            },
            core::{PCWSTR, w},
        };
        struct DesktopGuard {
            original: HDESK,
            isolated: HDESK,
        }
        impl Drop for DesktopGuard {
            fn drop(&mut self) {
                // SAFETY: Test windows and observer have already been destroyed.
                unsafe {
                    let _ = SetThreadDesktop(self.original);
                    let _ = CloseDesktop(self.isolated);
                }
            }
        }
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                // SAFETY: This test owns the window on the creating thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        unsafe extern "system" fn procedure(
            hwnd: HWND,
            message: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            if message == WM_CANCELMODE {
                // SAFETY: Only this private desktop thread's test window captures.
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            // SAFETY: Native callback parameters retain their ordinary processing.
            unsafe { DefWindowProcW(hwnd, message, w, l) }
        }
        // SAFETY: This fresh thread has no windows/hooks. Its private desktop is
        // never activated. No SendInput call occurs anywhere in this test.
        let _desktop = unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteDesktopCapture-{}-{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let isolated = CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x10000000,
                None,
            )
            .unwrap();
            let guard = DesktopGuard { original, isolated };
            SetThreadDesktop(isolated).unwrap();
            guard
        };
        let tracker = WindowTracker::new().unwrap();
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            lpszClassName: w!("AnyRemote.DesktopCaptureCleanup.Test"),
            ..Default::default()
        };
        // SAFETY: Static callback/class lifetime; windows remain private and hidden.
        unsafe {
            assert_ne!(RegisterClassW(&class), 0);
        }
        let create = || {
            // SAFETY: Class/callback are live; creating thread owns each window.
            Window(
                unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        class.lpszClassName,
                        w!(""),
                        WS_POPUP,
                        0,
                        0,
                        100,
                        100,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .unwrap(),
            )
        };
        let origin = create();
        let menu = create();
        let original = tracker.track(origin.0).unwrap();
        let retained = PointerOrigin::new(original).unwrap();
        let mut gesture = DesktopGesture::default();
        // SAFETY: Capture affects only this background test thread's own window;
        // it neither changes the input desktop nor inserts any mouse event.
        unsafe {
            SetCapture(menu.0);
        }
        assert_eq!(retained.capture().unwrap(), Some(menu.0));
        gesture.cancel(std::slice::from_ref(&retained)).unwrap();
        assert!(retained.capture().unwrap().is_none());
        gesture.cancel(std::slice::from_ref(&retained)).unwrap();
        drop(gesture);
        drop(retained);
        drop(menu);
        drop(origin);
        // SAFETY: Every window of this test-owned class is now destroyed.
        unsafe {
            UnregisterClassW(class.lpszClassName, None).unwrap();
        }
    })
    .join()
    .expect("isolated capture handoff test panicked");
}

#[test]
fn desktop_cancel_pointer_without_origin_succeeds_for_protected_surfaces() {
    let mut gesture = DesktopGesture::default();
    assert!(cancel_pointer(&[], &[], &mut gesture, None, true).is_ok());
    assert!(matches!(
        cancel_pointer(&[], &[], &mut gesture, None, false),
        Err(Error::StaleTarget)
    ));
}

#[test]
fn cross_thread_embedded_child_avoids_false_data_drag_and_cancels_attached_root_capture() {
    std::thread::spawn(|| {
        use windows::{
            Win32::{
                Foundation::{LPARAM, LRESULT, WPARAM},
                System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
            },
            core::{PCWSTR, w},
        };

        struct DesktopGuard {
            original: HDESK,
            isolated: HDESK,
        }
        impl Drop for DesktopGuard {
            fn drop(&mut self) {
                // SAFETY: All test windows and helper threads exit before restoring desktop.
                unsafe {
                    let _ = SetThreadDesktop(self.original);
                    let _ = CloseDesktop(self.isolated);
                }
            }
        }

        unsafe extern "system" fn parent_proc(
            hwnd: HWND,
            message: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            if message == WM_APP {
                // SAFETY: Runs on the private parent UI thread; never touches host desktop.
                unsafe { SetCapture(hwnd) };
                return LRESULT(1);
            }
            if message == WM_CANCELMODE {
                // SAFETY: Releases capture held by this private parent test window.
                unsafe {
                    let _ = ReleaseCapture();
                }
                return LRESULT(0);
            }
            // SAFETY: Standard forwarding for this private test window.
            unsafe { DefWindowProcW(hwnd, message, w, l) }
        }

        // SAFETY: Fresh thread without windows/hooks; never activates its desktop.
        let _desktop = unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteAttachedChildCancel-{}-{}",
                std::process::id(),
                GetCurrentThreadId()
            )
            .encode_utf16()
            .chain(Some(0))
            .collect();
            let isolated = CreateDesktopW(
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x10000000,
                None,
            )
            .unwrap();
            let guard = DesktopGuard { original, isolated };
            SetThreadDesktop(isolated).unwrap();
            guard
        };

        let class = WNDCLASSW {
            lpfnWndProc: Some(parent_proc),
            lpszClassName: w!("AnyRemote.AttachedChildCancel.Test"),
            ..Default::default()
        };
        // SAFETY: Static class/proc lives beyond every test window created below.
        unsafe {
            assert_ne!(RegisterClassW(&class), 0);
        }

        // SAFETY: Borrow this thread's isolated desktop handle for the helper UI thread.
        let desk_raw = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() }.0 as usize;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let parent_thread = std::thread::spawn(move || {
            // SAFETY: Join the isolated inactive test desktop and pump its own messages.
            unsafe {
                SetThreadDesktop(HDESK(desk_raw as _)).unwrap();
                let root = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("AnyRemote.AttachedChildCancel.Test"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    120,
                    120,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                ready_tx
                    .send((root.0 as usize, GetCurrentThreadId()))
                    .unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
                let _ = DestroyWindow(root);
            }
        });
        let (root_raw, parent_tid) = ready_rx.recv().unwrap();
        let root_hwnd = HWND(root_raw as _);

        // Create a cross-thread child (emulating WebView2 inside Tauri) so
        // Windows attaches the two threads' input queues via AttachThreadInput.
        // SAFETY: Child of our private isolated parent window.
        let child_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_CHILD,
                0,
                0,
                80,
                80,
                Some(root_hwnd),
                None,
                None,
                None,
            )
            .unwrap()
        };

        let tracker = WindowTracker::new().unwrap();
        let tracked_root = tracker.track(root_hwnd).unwrap();
        let origin = PointerOrigin::from_hit(tracked_root, child_hwnd).unwrap();
        assert_ne!(origin.thread_id(), parent_tid);

        // Cross-thread embedded child must NOT arm a same-thread DisplayPress
        // (which would reject normal Left-UP clicks with `StaleInput`).
        let desktop_obj = Desktop::observe().unwrap();
        assert!(
            DisplayPress::arm(
                &origin,
                1,
                &snapshot(),
                ScreenPoint { x: -100, y: 10 },
                &desktop_obj
            )
            .is_none()
        );

        // Have the attached parent thread take SetCapture (like Tauri/WebView2).
        assert_eq!(
            // SAFETY: Synchronous message to our own private pumping parent thread.
            unsafe { SendMessageW(root_hwnd, WM_APP, None, None) },
            LRESULT(1)
        );
        assert!(matches!(origin.capture(), Err(Error::CleanupPending)));
        assert_eq!(origin.attached_root_capture().unwrap(), Some(root_hwnd));

        // DesktopGesture::cancel must deliver WM_CANCELMODE to the attached
        // root capture and converge cleanly instead of deadlocking forever.
        let mut gesture = DesktopGesture::default();
        let origins = std::slice::from_ref(&origin);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut cleared = false;
        while std::time::Instant::now() < deadline {
            match gesture.cancel(origins) {
                Ok(()) => {
                    cleared = true;
                    break;
                }
                Err(Error::CleanupPending) => {
                    let mut msg = MSG::default();
                    // SAFETY: Pump SendMessageCallbackW completions on this thread.
                    unsafe {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            DispatchMessageW(&msg);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) => panic!("unexpected cancel error: {err:?}"),
            }
        }
        assert!(cleared, "attached root capture cancellation deadlocked");
        assert_eq!(origin.capture().unwrap(), None);

        drop(gesture);
        drop(origin);
        drop(tracker);
        // SAFETY: Destroy private child and stop helper thread cleanly.
        unsafe {
            let _ = DestroyWindow(child_hwnd);
            PostThreadMessageW(parent_tid, WM_QUIT, WPARAM(0), LPARAM(0)).unwrap();
        }
        parent_thread.join().unwrap();
        // SAFETY: No windows of this test class remain.
        unsafe {
            UnregisterClassW(class.lpszClassName, None).unwrap();
        }
    })
    .join()
    .expect("cross-thread embedded child test panicked");
}
