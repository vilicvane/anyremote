//! Native writes are confined to exact own HWNDs on a fresh non-input desktop
//! in an isolated test process. Never switches desktop or synthesizes input.
use super::*;
use crate::runtime::cleanup::tests::native_test_desktop;
use anyremote_windows_control::WindowTracker;
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
    },
    core::w,
};

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: only the system's messages for this test's own registered class.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
struct Fixture {
    hwnd: HWND,
    _pixels: crate::native::PhysicalPixels,
}
impl Fixture {
    fn new(style: WINDOW_STYLE) -> Self {
        let pixels = crate::native::PhysicalPixels::new().unwrap();
        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            // SAFETY: static local callback and class, without foreign code.
            let registered = unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: HINSTANCE(GetModuleHandleW(None).unwrap().0),
                    lpszClassName: w!("AnyRemote.Mode.PrivateFixture"),
                    ..Default::default()
                })
            };
            assert_ne!(registered, 0);
        });
        // SAFETY: the isolated test selected its own non-input desktop before
        // this call. This HWND cannot appear on the user's input desktop.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("AnyRemote.Mode.PrivateFixture"),
                w!("Native mode fixture"),
                style | WS_VISIBLE,
                120,
                130,
                640,
                480,
                None,
                None,
                Some(HINSTANCE(GetModuleHandleW(None).unwrap().0)),
                None,
            )
            .unwrap()
        };
        Self {
            hwnd,
            _pixels: pixels,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: own same-thread HWND on the still-retained private desktop.
        unsafe { DestroyWindow(self.hwnd).unwrap() };
    }
}
fn pump() {
    let mut message = MSG::default();
    // SAFETY: dispatch only this fixture thread's private-desktop messages.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
fn observation(target: &TrackedWindow) -> Observation {
    let limit = Instant::now() + Duration::from_secs(3);
    loop {
        pump();
        match inspect(target) {
            Ok(value) => return value,
            Err(error)
                if matches!(
                    error.downcast_ref::<ControlError>(),
                    Some(ControlError::StateChanged)
                ) && Instant::now() < limit =>
            {
                std::thread::yield_now()
            }
            result => panic!("native observation: {result:?}"),
        }
    }
}
fn completion(worker: &mut Worker) -> Completion {
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        pump();
        if let Some(value) = worker.try_complete() {
            return value;
        }
        assert!(Instant::now() < limit, "native mode worker did not return");
        std::thread::yield_now();
    }
}
fn apply(worker: &mut Worker, target: &TrackedWindow, action: Action) -> Observation {
    let expected = observation(target);
    worker.submit(target, expected, action, || Ok(())).unwrap();
    match completion(worker) {
        Completion::Finished { result, .. } => result.unwrap(),
        Completion::Rejected(error) => panic!("unexpected prewrite rejection: {error:#}"),
        Completion::Cancelled => panic!("unexpected cancellation"),
    }
    observation(target)
}

#[test]
fn native_minimize_restore_and_explicit_normal_keep_distinct_restore_targets() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::native_minimize_restore_and_explicit_normal_keep_distinct_restore_targets"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW | WS_MAXIMIZE);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let original = observation(&target);
        assert_eq!(original.mode(), WindowMode::Maximized);
        let mut worker = Worker::new(0);
        let minimized = apply(
            &mut worker,
            &target,
            Action::Mode(WindowModeAction::Minimize),
        );
        assert_eq!(minimized.mode(), WindowMode::Minimized);
        assert_ne!(minimized.placement().flags & WPF_RESTORETOMAXIMIZED.0, 0);
        assert_eq!(minimized.placement().normal, original.placement().normal);
        // Explicit Maximize is not the authorized reveal semantics of Restore.
        worker
            .submit(
                &target,
                minimized,
                Action::Mode(WindowModeAction::Maximize),
                || Ok(()),
            )
            .unwrap();
        match completion(&mut worker) {
            Completion::Rejected(error) => assert!(matches!(
                error.downcast_ref::<ControlError>(),
                Some(ControlError::NotForeground)
            )),
            _ => panic!("minimized explicit maximize bypassed the foreground check"),
        }
        assert!(minimized.same_placement(&observation(&target)));
        let restored = apply(
            &mut worker,
            &target,
            Action::Mode(WindowModeAction::Restore),
        );
        assert_eq!(restored.mode(), WindowMode::Maximized);
        let normal = apply(
            &mut worker,
            &target,
            Action::Mode(WindowModeAction::ShowNormal),
        );
        assert_eq!(normal.mode(), WindowMode::Normal);
        assert_eq!(normal.placement().flags & WPF_RESTORETOMAXIMIZED.0, 0);
        worker
            .submit(
                &target,
                normal,
                Action::Restore(original.placement()),
                || Ok(()),
            )
            .unwrap();
        match completion(&mut worker) {
            Completion::Rejected(error) => assert!(matches!(
                error.downcast_ref::<ControlError>(),
                Some(ControlError::NotForeground)
            )),
            _ => panic!("automatic original-Max restoration may not reveal a background APP"),
        }
        assert!(normal.same_placement(&observation(&target)));
        let min_normal = apply(
            &mut worker,
            &target,
            Action::Mode(WindowModeAction::Minimize),
        );
        assert_eq!(min_normal.placement().flags & WPF_RESTORETOMAXIMIZED.0, 0);
        assert_eq!(
            apply(
                &mut worker,
                &target,
                Action::Mode(WindowModeAction::Restore)
            )
            .mode(),
            WindowMode::Normal
        );
        // A saved minimized/max-restore record is restored by the exact native
        // workspace values, without replacing its normal rectangle with client 0.
        let final_min = apply(&mut worker, &target, Action::Restore(minimized.placement()));
        assert!(minimized.placement().matches_actual(&final_min));
        assert_eq!(
            apply(
                &mut worker,
                &target,
                Action::Mode(WindowModeAction::Restore)
            )
            .mode(),
            WindowMode::Maximized
        );
    });
}

#[test]
fn native_original_placement_roundtrip_and_external_change_rejection() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::native_original_placement_roundtrip_and_external_change_rejection"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let original = observation(&target);
        let mut worker = Worker::new(0);
        apply(
            &mut worker,
            &target,
            Action::Mode(WindowModeAction::Minimize),
        );
        let restored = apply(&mut worker, &target, Action::Restore(original.placement()));
        assert!(original.placement().matches_actual(&restored));
        let stale = observation(&target);
        // SAFETY: model an external move only on this exact private own window.
        unsafe {
            SetWindowPos(
                fixture.hwnd,
                None,
                180,
                190,
                700,
                500,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .unwrap()
        };
        let moved = observation(&target);
        assert!(!stale.same_placement(&moved));
        worker
            .submit(
                &target,
                stale,
                Action::Restore(original.placement()),
                || Ok(()),
            )
            .unwrap();
        assert!(matches!(completion(&mut worker), Completion::Rejected(_)));
        assert!(moved.same_placement(&observation(&target)));
    });
}

#[test]
fn native_capability_and_foreground_refusal_do_not_mutate_the_root() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::native_capability_and_foreground_refusal_do_not_mutate_the_root"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let fixture = Fixture::new(WS_CAPTION | WS_SYSMENU);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let mut worker = Worker::new(0);
        for action in [WindowModeAction::Minimize, WindowModeAction::Maximize] {
            let before = observation(&target);
            worker
                .submit(&target, before, Action::Mode(action), || Ok(()))
                .unwrap();
            assert!(matches!(completion(&mut worker), Completion::Rejected(_)));
            assert!(before.same_placement(&observation(&target)));
        }
        let fixture2 = Fixture::new(WS_OVERLAPPEDWINDOW);
        let target2 = tracker.track(fixture2.hwnd).unwrap();
        let before = observation(&target2);
        worker
            .submit(
                &target2,
                before,
                Action::Mode(WindowModeAction::Maximize),
                || Ok(()),
            )
            .unwrap();
        match completion(&mut worker) {
            Completion::Rejected(error) => assert!(matches!(
                error.downcast_ref::<ControlError>(),
                Some(ControlError::NotForeground)
            )),
            _ => panic!("background maximize was not rejected"),
        }
        assert!(before.same_placement(&observation(&target2)));
        worker
            .submit(
                &target2,
                observation(&target2),
                Action::Restore(observation(&target).placement()),
                || Ok(()),
            )
            .unwrap();
        assert!(
            matches!(completion(&mut worker), Completion::Rejected(_)),
            "another retained window's placement must never be applied"
        );
        assert!(before.same_placement(&observation(&target2)));
    });
}

#[test]
fn native_saved_placement_matching_rejects_lost_restore_flag_and_mixed_samples() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::native_saved_placement_matching_rejects_lost_restore_flag_and_mixed_samples"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let original = observation(&target);
        let mut changed = original;
        changed.revisions[2] += 1;
        assert!(
            original.same_placement(&changed),
            "input/focus is not geometry ownership"
        );
        changed.revisions[0] += 1;
        assert!(!original.same_placement(&changed));
        changed = original;
        changed.placement.flags ^= WPF_RESTORETOMAXIMIZED.0;
        assert!(!original.placement().matches_actual(&changed));
        changed = original;
        changed.placement.normal.right += 1;
        assert!(!original.placement().matches_actual(&changed));
        let mut snapshot = target.snapshot().unwrap();
        snapshot.input_revision += 1;
        assert!(!original.matches_snapshot(&snapshot));
        snapshot.input_revision -= 1;
        snapshot.revision += 1;
        assert!(
            original.matches_snapshot(&snapshot),
            "unrelated global revision is not a torn sample"
        );
        let mut raw = original.placement();
        raw.flags |= WPF_ASYNCWINDOWPLACEMENT.0 | WPF_SETMINPOSITION.0;
        assert_eq!(
            raw.synchronous().flags.0,
            raw.flags & !WPF_ASYNCWINDOWPLACEMENT.0
        );
        assert_eq!(raw.synchronous().rcNormalPosition.left, raw.normal.left);
    });
}

#[test]
fn native_cancel_during_authorization_and_authority_rejection_never_write() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::native_cancel_during_authorization_and_authority_rejection_never_write"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let fixture = Fixture::new(WS_OVERLAPPEDWINDOW);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let original = observation(&target);
        let mut worker = Worker::new(0);
        let (entered, waiting) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        worker
            .submit(
                &target,
                original,
                Action::Mode(WindowModeAction::Minimize),
                move || {
                    entered.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.cancel();
        assert!(worker.busy());
        assert!(!worker.completed());
        assert!(worker.try_complete().is_none());
        release.send(()).unwrap();
        assert!(matches!(completion(&mut worker), Completion::Cancelled));
        assert!(original.same_placement(&observation(&target)));
        worker
            .submit(
                &target,
                observation(&target),
                Action::Mode(WindowModeAction::Minimize),
                || anyhow::bail!("original admitted session revoked"),
            )
            .unwrap();
        assert!(matches!(completion(&mut worker), Completion::Rejected(_)));
        assert!(original.same_placement(&observation(&target)));
    });
}
