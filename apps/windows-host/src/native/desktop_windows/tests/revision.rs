use super::*;
use anyremote_windows_control::UnavailableWindow;
use windows::Win32::{Foundation::E_FAIL, UI::Input::KeyboardAndMouse::EnableWindow};

#[test]
fn input_revision_and_disabled_style_do_not_revoke_ordinary_root_eligibility() {
    run(|| {
        let window = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (before, ids) = observed(&tracker);
        let original = selected(&before, window.0);
        let id = original.target.id().value();
        assert_eq!(ids, HashSet::from([id]));
        native_test_desktop::state_change_marker(&tracker, &original.target);
        let current = original.target.snapshot().unwrap();
        assert_ne!(current.input_revision, original.snapshot.input_revision);
        assert_eq!(current.id, original.snapshot.id);
        assert_eq!(current.owner, original.snapshot.owner);
        assert_eq!(current.visible, original.snapshot.visible);
        assert_eq!(current.window, original.snapshot.window);
        assert_eq!(
            roots(&tracker, &before, |candidate| candidate == id).unwrap(),
            ids
        );
        // SAFETY: disable only this private desktop's self-owned fixture. This
        // changes a real style bit but is not loss of directory eligibility.
        unsafe {
            let _ = EnableWindow(window.0, false);
        }
        native_test_desktop::state_change_marker(&tracker, &original.target);
        assert!(!original.target.snapshot().unwrap().enabled);
        assert_ne!(style(window.0, GWL_STYLE).unwrap(), original.style.0);
        assert_eq!(
            roots(&tracker, &before, |candidate| candidate == id).unwrap(),
            ids
        );
    });
}

#[test]
fn changed_eligibility_defers_published_root_then_obeys_real_hide_and_tool_state() {
    run(|| {
        for mode in [0u8, 1, 2] {
            let window = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
            let tracker = WindowTracker::new().unwrap();
            let (before, _) = observed(&tracker);
            let original = selected(&before, window.0);
            let id = original.target.id().value();
            // SAFETY: change only this owned private HWND, never a physical
            // desktop window; none of these operations request activation.
            unsafe {
                match mode {
                    0 => {
                        let _ = ShowWindow(window.0, SW_HIDE);
                    }
                    1 => {
                        SetWindowLongPtrW(
                            window.0,
                            GWL_EXSTYLE,
                            (original.extended_style.0 | WS_EX_TRANSPARENT.0) as isize,
                        );
                    }
                    _ => {
                        SetWindowLongPtrW(
                            window.0,
                            GWL_EXSTYLE,
                            (original.extended_style.0 | WS_EX_TOOLWINDOW.0) as isize,
                        );
                    }
                }
            }
            native_test_desktop::state_change_marker(&tracker, &original.target);
            let error = roots(&tracker, &before, |candidate| candidate == id).unwrap_err();
            assert!(
                matches!(error.downcast_ref::<Error>(), Some(Error::StateChanged)),
                "{error:#}"
            );
            assert!(roots(&tracker, &before, |_| false).unwrap().is_empty());
            let (after, ids) = observed(&tracker);
            let current = selected(&after, window.0);
            assert_eq!(current.target.id(), original.target.id());
            match mode {
                0 => {
                    assert!(!current.snapshot.visible);
                    assert!(
                        ids.is_empty(),
                        "hidden window must not be grandfathered into roots"
                    );
                }
                1 => {
                    assert_ne!(current.extended_style.0 & WS_EX_TRANSPARENT.0, 0);
                    assert!(
                        ids.is_empty(),
                        "click-through window must not be grandfathered into roots"
                    );
                }
                _ => {
                    assert_ne!(current.extended_style.0 & WS_EX_TOOLWINDOW.0, 0);
                    let grant = eligible(&tracker, &after, |_| false).unwrap();
                    assert!(
                        grant.overlays.contains(&id),
                        "standalone tool window reclassifies into overlays"
                    );
                }
            }
        }
    });
}

#[test]
fn unavailable_recovery_binds_current_strong_identity_and_does_not_mask_access_denial() {
    run(|| {
        let window = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let tracker = WindowTracker::new().unwrap();
        let (before, _) = observed(&tracker);
        let original = selected(&before, window.0);
        let id = original.target.id().value();
        // Fault-injection for the enumeration result only; the HWND and its
        // strong lifetime are real. This is not a claim of native access denial.
        let mut gap = DesktopSnapshot {
            revision: before.revision,
            windows: Vec::new(),
            unavailable: vec![UnavailableWindow {
                hwnd: window.0,
                z_order: 0,
                error: Error::StateChanged,
            }],
        };
        assert!(roots(&tracker, &gap, |_| false).unwrap().is_empty());
        assert!(matches!(
            roots(&tracker, &gap, |candidate| candidate == id)
                .unwrap_err()
                .downcast_ref::<Error>(),
            Some(Error::StateChanged)
        ));
        gap.unavailable[0].error = Error::Native {
            operation: "injected access check",
            source: windows::core::Error::from(E_ACCESSDENIED),
        };
        assert!(
            roots(&tracker, &gap, |candidate| candidate == id)
                .unwrap()
                .is_empty()
        );
        gap.unavailable[0].error = Error::Native {
            operation: "injected incomplete read",
            source: windows::core::Error::from(E_FAIL),
        };
        assert!(matches!(
            roots(&tracker, &gap, |candidate| candidate == id)
                .unwrap_err()
                .downcast_ref::<Error>(),
            Some(Error::StateChanged)
        ));
        drop(window);
        let replacement = Fixture::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, WINDOW_EX_STYLE(0), None);
        let next = tracker.track(replacement.0).unwrap();
        assert_ne!(next.id().value(), id);
        gap.unavailable[0] = UnavailableWindow {
            hwnd: replacement.0,
            z_order: 0,
            error: Error::StateChanged,
        };
        assert!(
            roots(&tracker, &gap, |candidate| candidate == id)
                .unwrap()
                .is_empty()
        );
    });
    assert!(rejected(&windows::core::Error::from(E_ACCESSDENIED), true).is_ok());
    assert!(rejected(&Error::StaleTarget, true).is_ok());
    assert!(rejected(&windows::core::Error::from(E_FAIL), false).is_ok());
    let error = rejected(&windows::core::Error::from(E_FAIL), true).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Error>(),
        Some(Error::StateChanged)
    ));
    assert!(format!("{error:#}").contains("80004005"));
}
