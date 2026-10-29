use super::*;

fn native(left: i32, dpi: u32) -> NativeDisplay {
    NativeDisplay {
        monitor: HMONITOR(std::ptr::dangling_mut()),
        bounds: Rect {
            left,
            top: -100,
            right: left + 1920,
            bottom: 980,
        },
        device_name: "DISPLAY1".into(),
        dpi: [dpi; 2],
        primary: true,
    }
}

fn state() -> State {
    State {
        open: true,
        revision: 0,
        native: Vec::new(),
        snapshots: Vec::new(),
    }
}

#[test]
fn unchanged_queries_preserve_identity_and_topology_changes_retire_it() {
    let mut state = state();
    state.update(vec![native(-1920, 96)], false).unwrap();
    let first = state.snapshots[0].clone();
    state.update(vec![native(-1920, 96)], false).unwrap();
    assert_eq!(first, state.snapshots[0]);
    state.update(vec![native(-1920, 144)], false).unwrap();
    assert!(state.revision > first.revision);
    assert_ne!(state.snapshots[0].id, first.id);
    state.update(vec![native(-1920, 96)], false).unwrap();
    assert_ne!(state.snapshots[0].id, first.id);
}

#[test]
fn delivered_display_event_expires_equal_geometry_for_aba_changes() {
    let mut state = state();
    state.update(vec![native(0, 96)], false).unwrap();
    let first = state.snapshots[0].clone();
    state.update(vec![native(0, 96)], true).unwrap();
    assert_eq!(state.snapshots[0].bounds, first.bounds);
    assert_ne!(state.snapshots[0].id, first.id);
    assert!(state.revision > first.revision);
}

#[test]
fn failed_observation_retires_identity_before_same_geometry_recovers() {
    let mut state = state();
    state.update(vec![native(0, 96)], false).unwrap();
    let first = state.snapshots[0].clone();
    assert!(matches!(
        state.observe(Err(Error::StateChanged), false),
        Err(Error::StateChanged)
    ));
    assert!(state.open);
    assert!(state.snapshots.is_empty());
    assert!(state.revision > first.revision);
    let failed_revision = state.revision;
    assert!(matches!(
        state.observe(Err(Error::StateChanged), false),
        Err(Error::StateChanged)
    ));
    assert_eq!(state.revision, failed_revision);
    state.update(vec![native(0, 96)], false).unwrap();
    assert_ne!(state.snapshots[0].id, first.id);
    assert_eq!(state.snapshots[0].bounds, first.bounds);
}

#[test]
fn last_monitor_removal_is_empty_and_recovers_with_a_new_identity() {
    let mut state = state();
    state.observe(Ok(vec![native(0, 96)]), false).unwrap();
    let first = state.snapshots[0].clone();
    state.observe(Ok(Vec::new()), false).unwrap();
    assert!(state.open);
    assert!(state.snapshots.is_empty());
    assert!(state.native.is_empty());
    assert!(state.revision > first.revision);
    let empty_revision = state.revision;
    state.observe(Ok(Vec::new()), false).unwrap();
    assert_eq!(state.revision, empty_revision);
    state.observe(Ok(vec![native(0, 96)]), false).unwrap();
    assert!(state.open);
    assert!(state.revision > empty_revision);
    assert_eq!(state.snapshots[0].bounds, first.bounds);
    assert_ne!(state.snapshots[0].id, first.id);
}

#[test]
fn invalid_native_geometry_retires_identity_without_closing_tracker() {
    let mut state = state();
    state.observe(Ok(vec![native(0, 96)]), false).unwrap();
    let first = state.snapshots[0].clone();
    let mut invalid = native(0, 96);
    invalid.bounds.right = invalid.bounds.left;
    assert!(matches!(
        state.observe(Ok(vec![invalid]), false),
        Err(Error::InvalidTarget(_))
    ));
    assert!(state.open);
    assert!(state.snapshots.is_empty());
    state.observe(Ok(vec![native(0, 96)]), false).unwrap();
    assert_ne!(state.snapshots[0].id, first.id);
}

#[test]
fn virtual_bounds_include_signed_origins_and_monitor_gaps() {
    let mut right = native(200, 144);
    right.device_name = "DISPLAY2".into();
    right.bounds.top = 200;
    right.bounds.bottom = 1280;
    let mut state = state();
    state.update(vec![native(-1920, 96), right], false).unwrap();
    assert_eq!(
        state.snapshots[0].virtual_bounds,
        Rect {
            left: -1920,
            top: -100,
            right: 2120,
            bottom: 1280
        }
    );
    assert!(
        !state
            .snapshots
            .iter()
            .any(|display| display.bounds.contains(100, 0))
    );
}

#[test]
fn exhausted_topology_revision_cannot_reuse_old_identities() {
    let mut state = state();
    state.update(vec![native(0, 96)], false).unwrap();
    state.revision = u64::MAX;
    assert!(matches!(
        state.observe(Ok(vec![native(1, 96)]), false),
        Err(Error::ObservationLost)
    ));
    assert!(!state.open);
    assert!(matches!(
        state.observe(Ok(vec![native(0, 96)]), false),
        Err(Error::Closed)
    ));
}

#[test]
fn closed_tracker_never_queries_or_revives_a_retained_display() {
    let shared = Rc::new(Shared {
        desktop: Desktop::observe().unwrap(),
        signals: Rc::new(Signals::default()),
        state: RefCell::new(State {
            open: false,
            ..state()
        }),
    });
    let target = TrackedDisplay {
        shared,
        id: DisplayId(1),
        monitor: HMONITOR::default(),
    };
    assert!(matches!(target.snapshot(), Err(Error::Closed)));
}

#[test]
fn hidden_top_level_notice_window_delivers_and_coalesces_topology_changes() {
    std::thread::spawn(|| {
        use windows::Win32::System::{StationsAndDesktops::*, Threading::GetCurrentThreadId};
        use windows::core::PCWSTR;

        struct IsolatedDesktop {
            original: HDESK,
            isolated: HDESK,
        }
        impl Drop for IsolatedDesktop {
            fn drop(&mut self) {
                // SAFETY: The notice window has been destroyed before this guard.
                unsafe {
                    let _ = SetThreadDesktop(self.original);
                    let _ = CloseDesktop(self.isolated);
                }
            }
        }
        // SAFETY: This fresh thread has no windows/hooks. Never activate this
        // private desktop and never send input or messages to the user's windows.
        let _desktop = unsafe {
            let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name: Vec<_> = format!(
                "AnyRemoteDisplayNotice-{}-{}",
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
            let guard = IsolatedDesktop { original, isolated };
            SetThreadDesktop(isolated).unwrap();
            guard
        };
        unsafe extern "system" fn count_window(_: HWND, parameter: LPARAM) -> BOOL {
            // SAFETY: EnumThreadWindows calls synchronously with the live count.
            unsafe { *(parameter.0 as *mut usize) += 1 };
            BOOL(1)
        }
        let count_windows = || {
            let mut count = 0usize;
            // SAFETY: Enumerate only this test thread; callback borrows count.
            unsafe {
                let _ = EnumThreadWindows(
                    GetCurrentThreadId(),
                    Some(count_window),
                    LPARAM((&mut count as *mut usize) as isize),
                );
            }
            count
        };
        let before = count_windows();
        observe_displays().unwrap();
        assert_eq!(count_windows(), before);
        let signals = Rc::new(Signals::default());
        let notice = NoticeWindow::new(signals.clone()).unwrap();
        // SAFETY: Read only our own hidden window's native parent/style.
        unsafe {
            assert_eq!(GetAncestor(notice.hwnd, GA_PARENT), GetDesktopWindow());
            assert_eq!(
                GetWindowLongW(notice.hwnd, GWL_STYLE) as u32 & WS_VISIBLE.0,
                0
            );
            // WM_SETTINGCHANGE has a pointer-shaped parameter and requires
            // synchronous delivery even when this fixture supplies null.
            SendMessageW(
                notice.hwnd,
                WM_SETTINGCHANGE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        let dispatch = || {
            let mut message = MSG::default();
            // SAFETY: Pump only this test-owned window's creating-thread queue.
            unsafe {
                while PeekMessageW(&mut message, Some(notice.hwnd), 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
        };
        dispatch();
        assert!(signals.changed.replace(false));
        assert!(!signals.topology_event.get());
        // SAFETY: Post only to the isolated test-owned notice window.
        unsafe {
            PostMessageW(Some(notice.hwnd), WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)).unwrap();
            PostMessageW(Some(notice.hwnd), WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)).unwrap();
        }
        dispatch();
        assert!(signals.changed.replace(false));
        assert!(!signals.changed.replace(false));
        assert!(signals.topology_event.replace(false));
    })
    .join()
    .expect("isolated display notice test panicked");
}
