use super::*;
use crate::runtime::cleanup::tests::native_test_desktop;
use windows::core::w;

#[test]
fn unwritten_viewport_preserves_hidden_restore_bounds_without_adopting_them() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::unwritten_viewport_preserves_hidden_restore_bounds_without_adopting_them"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        struct Owned(HWND);
        impl Drop for Owned {
            fn drop(&mut self) {
                // SAFETY: only this thread's own private fixture.
                unsafe { DestroyWindow(self.0).unwrap() };
            }
        }
        let _pixels = native::PhysicalPixels::new().unwrap();
        // SAFETY: self-owned maximized root on the private non-input desktop;
        // no foreground request or input injection is made.
        let window = Owned(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Natural viewport restore intent"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE,
                180,
                170,
                640,
                480,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();
        let authority = crate::windows_session::tests::local_granted();
        for mode_dirty in [false, true] {
            let mut source = Source::capture(&target, 0, false).unwrap();
            source.placement.begin_update().unwrap();
            let managed = source.modes.managed;
            // Exercise both cleanup owners. This models the existing dirty
            // latch, not a claim that this test performed a mode operation.
            source.modes.dirty = mode_dirty;
            let mut raw = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: exact self-owned HWND. Alter only its hidden saved normal
            // rectangle, keeping the current maximized geometry unchanged.
            unsafe {
                GetWindowPlacement(window.0, &mut raw).unwrap();
                raw.rcNormalPosition.right += 113;
                SetWindowPlacement(window.0, &raw).unwrap();
            }
            let changed = mode_native::inspect(&target).unwrap();
            assert_eq!(changed.window, managed.window);
            assert_eq!(changed.client, managed.client);
            assert!(!changed.same_placement(&managed));
            source.record_viewport_settled(false).unwrap();
            assert!(source.modes.external);
            assert_eq!(source.modes.managed, managed);
            assert!(!source.resize.busy() && !source.modes.pending());
            assert_eq!(TEST_PLACEMENT_PERMISSION.replace(Some(true)), None);
            let outcome = source.restore(&authority);
            TEST_PLACEMENT_PERMISSION.set(None);
            assert_eq!(outcome.unwrap(), RestoreStatus::PreservedExternal);
            assert!(changed.same_placement(&mode_native::inspect(&target).unwrap()));
        }
    });
}

#[test]
fn display_wait_preserves_hidden_maximized_placement_without_submitting_a_restore() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::display_wait_preserves_hidden_maximized_placement_without_submitting_a_restore"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        struct Owned(HWND);
        impl Drop for Owned {
            fn drop(&mut self) {
                // SAFETY: same-thread private fixture window only.
                unsafe { DestroyWindow(self.0).unwrap() };
            }
        }
        let _pixels = native::PhysicalPixels::new().unwrap();
        // SAFETY: self-owned maximized root on this thread's private, non-input
        // desktop. No foreground request, input injection or display change.
        let window = Owned(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Hidden placement ownership"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE,
                180,
                170,
                640,
                480,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();
        let mut source = Source::capture(&target, 0, true).unwrap();
        assert_eq!(source.modes.managed.mode(), WindowMode::Maximized);
        // Model the precise interval after a completed native mode write and
        // Admission/freeze, while Display is awaiting native confirmation.
        // No fake placement observation or bypass of the restoration body.
        source.modes.dirty = true;
        assert_eq!(
            source.placement.freeze_restore(|| Ok(true)).unwrap(),
            RestoreStatus::Ready
        );
        source.frozen = true;
        source.modes.cleanup = Cleanup::Display;
        let before = target.snapshot().unwrap();
        let mut raw = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: local buffer and the exact retained self-owned HWND. This is
        // an application-side change after the host's saved managed observation.
        unsafe {
            GetWindowPlacement(window.0, &mut raw).unwrap();
            raw.rcNormalPosition.right += 113;
            SetWindowPlacement(window.0, &raw).unwrap();
        }
        let changed = mode_native::inspect(&target).unwrap();
        let after = target.snapshot().unwrap();
        assert_eq!(
            (
                before.window,
                before.client,
                before.position_revision,
                before.layout_revision
            ),
            (
                after.window,
                after.client,
                after.position_revision,
                after.layout_revision
            )
        );
        assert!(!changed.same_placement(&source.modes.managed));
        let authority = crate::windows_session::tests::local_granted();
        assert_eq!(TEST_PLACEMENT_PERMISSION.replace(Some(true)), None);
        let result = source.restore_mode_viewport(&authority);
        TEST_PLACEMENT_PERMISSION.set(None);
        assert_eq!(result.unwrap(), RestoreStatus::PreservedExternal);
        assert!(source.modes.external);
        assert!(!source.modes.pending());
        assert!(matches!(
            source.modes.cleanup,
            Cleanup::Finished(RestoreStatus::PreservedExternal)
        ));
        assert!(changed.same_placement(&mode_native::inspect(&target).unwrap()));
    });
}
