//! A real prewrite source change is observed, not attributed to our resize.
//! These private-desktop tests exercise the production Source transaction;
//! they do not substitute an idle worker for a successful WGC frame.
use super::*;
use crate::runtime::viewport::test_observation::observe_restore;

fn start(source: &mut Source, size: [u32; 2]) -> (ResizeStart, native::ResizePlan) {
    let deadline = Instant::now() + BUDGET;
    observe(|| {
        let before = source.target.snapshot()?;
        let plan =
            native::ResizePlan::new(&before, size, native::WorkArea::for_window(&source.target)?)?;
        Ok((source.start_viewport_resize(plan, deadline)?, plan))
    })
}

fn finish_resize(source: &mut Source, ui: &Ui) {
    let deadline = Instant::now() + BUDGET;
    loop {
        ui.pump();
        pump();
        if let Some(completion) = source.take_resize_completion() {
            match completion {
                viewport_resize::Completion::Resized {
                    result: Ok(()),
                    applied: Some(_),
                } => return,
                other => panic!("unexpected owned resize completion: {other:?}"),
            }
        }
        assert!(Instant::now() < deadline, "native resize did not finish");
        thread::yield_now();
    }
}

fn move_source(ui: &Ui, target: &TrackedWindow) -> WindowSnapshot {
    let before = snapshot(target);
    ui.command(|done| UiCommand::Move(0, [before.window.left + 20, before.window.top + 16], done));
    let changed = snapshot(target);
    assert_ne!(changed.window, before.window);
    assert_eq!(changed.id, before.id);
    changed
}

#[test]
fn external_change_before_scale_keeps_natural_geometry_without_a_scale_marker() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::external_change_before_scale_keeps_natural_geometry_without_a_scale_marker"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let _permission = Permission::new(true);
        let host = runtime();
        let ui = Ui::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(ui.windows[0]).unwrap();
        let mut source = source(&target);
        observe(|| source.placement.begin_update());
        let external = move_source(&ui, &target);
        assert_eq!(
            observe(|| source.begin_viewport_scale(192)),
            ResizePreparation::PreservedExternal
        );
        assert!(!source.placement.pending_native_update());
        assert!(!source.resize.busy());
        observe(|| source.record_viewport_settled(false));
        assert_eq!(
            observe_restore(|| source.restore(&host.authority)),
            RestoreStatus::PreservedExternal
        );
        assert_eq!(snapshot(&target).window, external.window);
        assert_eq!(snapshot(&target).client, external.client);
        // No actual display adapter is involved: this tests the pre-IOCTL
        // Source gate and its cleanup, not an applied 192-DPI transition.
    });
}

#[test]
fn stable_prewrite_change_preserves_natural_geometry_and_allows_the_next_request() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::stable_prewrite_change_preserves_natural_geometry_and_allows_the_next_request"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let _permission = Permission::new(true);
        let host = runtime();
        let ui = Ui::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(ui.windows[0]).unwrap();
        let sibling = tracker.track(ui.windows[1]).unwrap();
        let sibling_before = snapshot(&sibling);
        for next_request in [false, true] {
            let mut source = source(&target);
            observe(|| source.placement.begin_update());
            let external = move_source(&ui, &target);
            let size = [external.client.width() + 32, external.client.height() + 24];
            let (started, prepared) = start(&mut source, size);
            assert!(!prepared.is_noop());
            assert_eq!(started, ResizeStart::PreservedExternal);
            assert!(!source.resize.busy(), "preserved request queued a write");
            observe(|| source.record_viewport_settled(false));
            assert_eq!(snapshot(&target).window, external.window);
            assert_eq!(snapshot(&target).client, external.client);

            let expected = if next_request {
                // Only a new explicit request establishes the next baseline;
                // settling the first request never retries its native write.
                observe(|| source.modes.before_update(&target, true));
                observe(|| source.placement.begin_update());
                let (started, next) = start(&mut source, size);
                assert_eq!(started, ResizeStart::Submitted);
                finish_resize(&mut source, &ui);
                observe(|| source.record_viewport_settled(true));
                let actual = snapshot(&target);
                assert_eq!(actual.window, next.outer);
                assert_eq!([actual.client.width(), actual.client.height()], next.client);
                actual
            } else {
                external
            };
            assert_eq!(
                observe_restore(|| source.restore(&host.authority)),
                RestoreStatus::PreservedExternal
            );
            let after = snapshot(&target);
            assert_eq!(after.id, expected.id);
            assert_eq!(after.window, expected.window);
            assert_eq!(after.client, expected.client);
            assert_eq!(snapshot(&sibling).window, sibling_before.window);
        }
    });
}

#[test]
fn noop_and_natural_size_settlement_do_not_claim_an_external_change() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::noop_and_natural_size_settlement_do_not_claim_an_external_change"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let _permission = Permission::new(true);
        let host = runtime();
        let ui = Ui::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(ui.windows[0]).unwrap();
        for no_plan in [false, true] {
            let mut source = source(&target);
            observe(|| source.placement.begin_update());
            let external = move_source(&ui, &target);
            if !no_plan {
                let (started, noop) = start(
                    &mut source,
                    [external.client.width(), external.client.height()],
                );
                assert!(noop.is_noop());
                assert_eq!(started, ResizeStart::PreservedExternal);
            }
            // The same no-write settlement is used when fixed/maximized source
            // sizing deliberately skipped ResizePlan altogether.
            observe(|| source.record_viewport_settled(false));
            assert!(!source.resize.busy());
            assert_eq!(
                observe_restore(|| source.restore(&host.authority)),
                RestoreStatus::PreservedExternal
            );
            assert_eq!(snapshot(&target).window, external.window);
            assert_eq!(snapshot(&target).client, external.client);
        }
    });
}

#[test]
fn submitted_resize_never_falls_back_to_unwritten_settlement() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::submitted_resize_never_falls_back_to_unwritten_settlement"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let _permission = Permission::new(true);
        let host = runtime();
        let ui = Ui::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(ui.windows[0]).unwrap();
        let mut source = source(&target);
        observe(|| source.placement.begin_update());
        let before = snapshot(&target);
        let (started, _) = start(
            &mut source,
            [before.client.width() + 40, before.client.height() + 20],
        );
        assert_eq!(started, ResizeStart::Submitted);
        assert!(source.record_viewport_settled(false).is_err());
        finish_resize(&mut source, &ui);
        let external = move_source(&ui, &target);
        let failure = observe(|| match source.record_viewport_settled(true) {
            Err(error) if transient_observation(&error) => Err(error),
            Err(error) => Ok(error),
            Ok(()) => panic!("post-write external movement was attributed to the resize"),
        });
        assert!(failure.to_string().contains("source placement changed"));
        assert_eq!(
            observe_restore(|| source.restore(&host.authority)),
            RestoreStatus::PreservedExternal
        );
        assert_eq!(snapshot(&target).window, external.window);
    });
}
