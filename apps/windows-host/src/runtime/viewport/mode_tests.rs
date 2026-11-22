//! Actual own HWND mode/placement round trips on the existing private desktop
//! fixture. Only the same-epoch permission is supplied by cfg(test); no real
//! input, Default desktop window, capture, display IOCTL or VM is involved.
use super::*;
use anyremote_session::{WindowMode, WindowModeAction};

fn child(name: &str) -> bool {
    native_test_desktop::isolated(&format!(
        "runtime::viewport::parked::tests::mode_tests::{name}"
    ))
}

fn apply(source: &mut Source, ui: &Ui, action: WindowModeAction) -> WindowMode {
    observe(|| source.modes.test_submit(&source.target, action, false));
    let deadline = Instant::now() + BUDGET;
    loop {
        ui.pump();
        pump();
        match source.modes.test_poll(&source.target) {
            Ok(Some(actual)) => {
                observe(|| source.placement.record_mode_applied(&actual));
                return actual.mode();
            }
            Ok(None) => {}
            Err(error) if transient_observation(&error) => {}
            Err(error) => panic!("own mode completion: {error:#}"),
        }
        assert!(Instant::now() < deadline, "own mode did not finish");
        thread::sleep(Duration::from_millis(2));
    }
}

fn restore(source: &mut Source, ui: &Ui, authority: &Authority) -> RestoreStatus {
    let deadline = Instant::now() + BUDGET;
    loop {
        ui.pump();
        pump();
        match source.restore(authority) {
            Ok(RestoreStatus::Pending(_) | RestoreStatus::Ready) => {}
            Ok(terminal) => return terminal,
            Err(error) if transient_observation(&error) => {}
            Err(error) => panic!("own mode restore: {error:#}"),
        }
        assert!(
            Instant::now() < deadline,
            "own mode restoration did not finish"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn parked_minimized_viewport_restores_original_normal_bounds_without_touching_selected_root() {
    if child(
        "parked_minimized_viewport_restores_original_normal_bounds_without_touching_selected_root",
    ) {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let mut runtime = runtime();
    let first = runtime.tracker.track(ui.windows[0]).unwrap();
    let second = runtime.tracker.track(ui.windows[1]).unwrap();
    let original = snapshot(&first);
    let other = snapshot(&second);
    let mut owned = source(&first);
    resized(&mut owned, &ui, 0, [640, 420]);
    assert_eq!(
        apply(&mut owned, &ui, WindowModeAction::Minimize),
        WindowMode::Minimized
    );
    runtime.viewport.source = Some(owned);
    runtime
        .viewport
        .park_placement(&identity(11, &first))
        .unwrap();
    runtime.viewport.source = Some(source(&second));
    assert!(matches!(
        runtime.retire_parked_placement(11),
        CleanupResult::Pending { .. }
    ));
    let deadline = Instant::now() + BUDGET;
    while runtime.viewport.parked_cleanup_pending() {
        ui.pump();
        pump();
        let _ = runtime.advance_parked_placements(true);
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    let actual = snapshot(&first);
    assert!(!actual.minimized && !actual.maximized);
    assert_eq!(actual.window, original.window);
    assert_eq!(actual.client, original.client);
    assert_eq!(snapshot(&second).window, other.window);
    assert_eq!(snapshot(&second).client, other.client);
}

#[test]
fn initially_minimized_source_restores_its_native_saved_normal_bounds_and_mode() {
    if child("initially_minimized_source_restores_its_native_saved_normal_bounds_and_mode") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let runtime = runtime();
    let target = runtime.tracker.track(ui.windows[0]).unwrap();
    ui.mode(0, SW_SHOWMINNOACTIVE);
    let before = observe(|| crate::runtime::window_mode::native::inspect(&target));
    assert_eq!(before.mode(), WindowMode::Minimized);
    let mut owned = observe(|| Source::capture(&target, 0, true));
    assert_eq!(
        apply(&mut owned, &ui, WindowModeAction::ShowNormal),
        WindowMode::Normal
    );
    resized(&mut owned, &ui, 0, [650, 430]);
    assert_eq!(
        restore(&mut owned, &ui, &runtime.authority),
        RestoreStatus::Restored
    );
    let after = observe(|| crate::runtime::window_mode::native::inspect(&target));
    assert_eq!(after.mode(), WindowMode::Minimized);
    assert!(before.placement().matches_actual(&after));
}

#[test]
fn missing_mode_readback_preserves_changed_window_instead_of_pending_forever() {
    if child("missing_mode_readback_preserves_changed_window_instead_of_pending_forever") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let runtime = runtime();
    let target = runtime.tracker.track(ui.windows[0]).unwrap();
    let mut owned = source(&target);
    observe(|| {
        owned
            .modes
            .test_submit(&target, WindowModeAction::Minimize, true)
    });
    let deadline = Instant::now() + BUDGET;
    loop {
        ui.pump();
        pump();
        match owned.modes.test_poll(&target) {
            Ok(None) => {}
            Err(error) if transient_observation(&error) => {}
            Err(error) => {
                assert!(error.to_string().contains("without attributable placement"));
                break;
            }
            Ok(Some(_)) => panic!("unmeasured changed placement was adopted"),
        };
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(snapshot(&target).minimized);
    assert_eq!(
        restore(&mut owned, &ui, &runtime.authority),
        RestoreStatus::PreservedExternal
    );
    assert!(snapshot(&target).minimized);
}

#[test]
fn external_mode_change_is_preserved_and_background_original_max_does_not_loop() {
    if child("external_mode_change_is_preserved_and_background_original_max_does_not_loop") {
        return;
    }
    let _desktop = native_test_desktop::TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let _permission = Permission::new(true);
    let ui = Ui::new();
    let runtime = runtime();
    let target = runtime.tracker.track(ui.windows[0]).unwrap();
    ui.mode(0, SW_SHOWMAXIMIZED);
    assert!(snapshot(&target).maximized);
    let mut owned = source(&target);
    assert_eq!(
        apply(&mut owned, &ui, WindowModeAction::ShowNormal),
        WindowMode::Normal
    );
    assert_eq!(
        restore(&mut owned, &ui, &runtime.authority),
        RestoreStatus::PreservedExternal
    );
    assert!(!snapshot(&target).maximized);
    let mut next = source(&target);
    assert_eq!(
        apply(&mut next, &ui, WindowModeAction::Minimize),
        WindowMode::Minimized
    );
    ui.mode(0, SW_SHOWNOACTIVATE);
    assert!(!snapshot(&target).minimized);
    assert_eq!(
        restore(&mut next, &ui, &runtime.authority),
        RestoreStatus::PreservedExternal
    );
    assert!(!snapshot(&target).minimized);
}
