use super::*;

fn apply_resize(
    source: &mut Source,
    ui: &Ui,
    size: [u32; 2],
    area: native::WorkArea,
) -> (WindowSnapshot, native::ResizePlan) {
    observe(|| source.placement.begin_update());
    let deadline = Instant::now() + BUDGET;
    observe(|| {
        let before = source.target.snapshot()?;
        let plan = native::ResizePlan::new(&before, size, area)?;
        assert!(!plan.is_noop());
        source.placement.prepare_resize_plan(&plan)?;
        source.resize.submit(&source.target, plan, None, deadline)?;
        loop {
            ui.pump();
            pump();
            if let Some(done) = source.take_resize_completion() {
                return match done {
                    viewport_resize::Completion::Resized {
                        result: Ok(()),
                        applied: Some(_),
                    } => Ok((before, plan)),
                    // A late WinEvent can invalidate the observation even after
                    // SetWindowPos returned on the fixture UI thread. Only an
                    // explicit proof of *no* write permits fresh preparation.
                    viewport_resize::Completion::Resized {
                        result: Err(error),
                        applied: None,
                    } if error.is::<native::ResizeNotApplied>() => {
                        Err(error.downcast::<native::ResizeNotApplied>().unwrap().0)
                    }
                    other => panic!("unexpected native resize completion: {other:?}"),
                };
            }
            assert!(Instant::now() < deadline, "native resize did not finish");
            thread::yield_now();
        }
    })
}

// Exercise both the native write and the lease that must own its new anchor.
// The windows belong to the fixture; "reachable" here means physical geometry.
#[test]
fn edge_resize_fits_client_and_restores_only_our_placement() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::edge_resize_fits_client_and_restores_only_our_placement"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let _apartment = native::Apartment::new().unwrap();
        let _pixels = native::PhysicalPixels::new().unwrap();
        let ui = Ui::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(ui.windows[0]).unwrap();
        let sibling = tracker.track(ui.windows[1]).unwrap();
        let sibling_before = snapshot(&sibling);
        let area = native::WorkArea::for_window(&target).unwrap();
        let work = area.work;
        let starting = snapshot(&target);
        let corner = [
            work.right - i32::try_from(starting.window.width()).unwrap() + 32,
            work.bottom - i32::try_from(starting.window.height()).unwrap() + 16,
        ];

        for external_move in [false, true] {
            ui.command(|done| UiCommand::Move(0, corner, done));
            let original = snapshot(&target);
            assert_eq!([original.window.left, original.window.top], corner);
            let mut source = source(&target);
            // First explicitly request the current size while already partly
            // outside the work area. Then grow beyond its right and bottom edge.
            for size in [
                [original.client.width(), original.client.height()],
                [8192, 8192],
            ] {
                let (before, plan) = apply_resize(&mut source, &ui, size, area);
                observe(|| source.record_viewport_applied());
                let actual = snapshot(&target);
                assert_eq!(actual.window, plan.outer);
                assert_eq!([actual.client.width(), actual.client.height()], plan.client);
                assert!(work.contains(actual.client.left, actual.client.top));
                assert!(work.contains(actual.client.right - 1, actual.client.bottom - 1));
                eprintln!(
                    "work {:?}, before {:?}, requested {size:?}, actual {:?}, client {:?}",
                    work, before.window, actual.window, actual.client
                );
            }

            let expected = if external_move {
                let fitted = snapshot(&target);
                ui.command(|done| {
                    UiCommand::Move(0, [fitted.window.left + 25, fitted.window.top + 12], done)
                });
                let moved = snapshot(&target);
                assert_ne!(moved.window, fitted.window);
                moved
            } else {
                original
            };
            let frozen = observe(|| match source.placement.freeze_restore(|| Ok(true))? {
                RestoreStatus::Pending(viewport_placement::PendingReason::Observation) => {
                    Err(anyremote_windows_control::Error::StateChanged.into())
                }
                outcome => Ok(outcome),
            });
            if external_move {
                assert_eq!(frozen, RestoreStatus::PreservedExternal);
            } else {
                assert_eq!(frozen, RestoreStatus::Ready);
            }
            let deadline = Instant::now() + BUDGET;
            loop {
                ui.pump();
                pump();
                let status = source.placement.restore_after_display(|| Ok(true)).unwrap();
                if !matches!(status, RestoreStatus::Pending(_)) {
                    assert_eq!(
                        status,
                        if external_move {
                            RestoreStatus::PreservedExternal
                        } else {
                            RestoreStatus::Restored
                        }
                    );
                    break;
                }
                assert!(Instant::now() < deadline, "restore remained {status:?}");
                thread::yield_now();
            }
            let restored = snapshot(&target);
            assert_eq!(restored.window, expected.window);
            assert_eq!(restored.client, expected.client);
            assert_eq!(restored.dpi, expected.dpi);
            let untouched = snapshot(&sibling);
            assert_eq!(untouched.window, sibling_before.window);
            assert_eq!(untouched.client, sibling_before.client);
        }
    });
}
