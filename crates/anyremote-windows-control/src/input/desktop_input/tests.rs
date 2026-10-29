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
        let mut scope = vec![original];
        // SAFETY: Capture affects only this background test thread's own window;
        // it neither changes the input desktop nor inserts any mouse event.
        unsafe {
            SetCapture(menu.0);
        }
        assert_eq!(scope[0].capture_for_cleanup().unwrap(), Some(menu.0));
        extend_desktop_capture(&tracker.input_registry(), &mut scope).unwrap();
        assert_eq!(scope.len(), 2);
        assert_eq!(scope[1].hwnd(), menu.0);
        extend_desktop_capture(&tracker.input_registry(), &mut scope).unwrap();
        assert_eq!(scope.len(), 2);
        scope[1].cancel_capture().unwrap();
        assert!(scope[0].capture_for_cleanup().unwrap().is_none());
        drop(scope);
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
