//! Exercise the public try path's real preparation/submission boundaries. The
//! injection callback records calls only; no native input or desktop is used.
use super::*;
use std::cell::Cell;

#[test]
fn returning_to_the_accepted_down_frame_checks_the_entire_captured_interval() {
    // The paired Terminal kept presenting its initial placement through two
    // turns. Its first captured MOVE occurred after the frame's input stamp.
    let down = PressPlacement {
        input: 815,
        position: 2,
        layout: 1,
    };
    let mut motion = WindowMotion {
        down: Some(down),
        translation: None,
    };
    assert!(motion.check_return(down, 973).is_err());
    motion.submitted(Some(829));
    motion.submitted(Some(971));
    assert_eq!(motion.check_return(down, 973).unwrap(), 829);
    assert_eq!(
        motion
            .check_return(PressPlacement { input: 818, ..down }, 973)
            .unwrap(),
        829
    );

    for unbound in [
        PressPlacement { input: 814, ..down },
        PressPlacement {
            position: 1,
            ..down
        },
        PressPlacement { layout: 2, ..down },
    ] {
        assert!(motion.check_return(unbound, 973).is_err());
    }
    assert!(motion.check_return(down, 970).is_err());
    let intermediate = PressPlacement {
        input: 873,
        position: 31,
        ..down
    };
    assert_eq!(motion.check_return(intermediate, 973).unwrap(), 873);
}

#[test]
fn returning_to_down_cannot_bridge_a_move_delivered_outside_root_translation() {
    let down = PressPlacement {
        input: 815,
        position: 2,
        layout: 1,
    };
    let mut motion = WindowMotion {
        down: Some(down),
        translation: None,
    };
    motion.submitted(Some(829));
    motion.submitted(None);
    motion.submitted(Some(971));
    assert!(motion.check_return(down, 973).is_err());
}

#[test]
fn the_original_pressed_placement_must_still_match_the_actual_return() {
    let mut down = crate::window::tests::snapshot();
    down.foreground = true;
    down.input_revision = 815;
    down.position_revision = 2;
    let mut motion = WindowMotion::new(&down);
    motion.submitted(Some(829));
    motion.submitted(Some(971));
    let captured = CapturedFrame {
        presented: &down,
        motion: Some(motion),
    };
    let mut live = down.clone();
    live.position_revision = 75;
    live.input_revision = 973;
    assert_eq!(captured.check_from(&live).unwrap(), 829);
    let ordinary = CapturedFrame {
        presented: &down,
        motion: None,
    };
    assert!(ordinary.check_from(&live).is_err());
    for change in [
        |s: &mut WindowSnapshot| s.client.left += 1,
        |s: &mut WindowSnapshot| s.position_revision = 3,
        |s: &mut WindowSnapshot| s.layout_revision += 1,
        |s: &mut WindowSnapshot| s.foreground = false,
    ] {
        let mut other = live.clone();
        change(&mut other);
        assert!(captured.check_from(&other).is_err());
    }
}

#[test]
fn only_opted_in_geometry_observation_can_wait_without_submission() {
    for error in [Error::StateChanged, Error::StaleGeometry] {
        let prepared = observed_move_geometry::<u32>(Err(error), true);
        let calls = Cell::new(0);
        let result = submit_held_move(prepared, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(result, Ok(None)));
        assert_eq!(calls.get(), 0);
    }
    for error in [Error::StateChanged, Error::StaleGeometry] {
        let kind = std::mem::discriminant(&error);
        let prepared = observed_move_geometry::<u32>(Err(error), false);
        let calls = Cell::new(0);
        let result = submit_held_move(prepared, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_eq!(std::mem::discriminant(&result.unwrap_err()), kind);
        assert_eq!(calls.get(), 0, "ordinary API must keep the original error");
    }
}

#[test]
fn ended_root_foreign_capture_and_authority_errors_are_not_observation_waits() {
    for error in [
        Error::StaleTarget,
        Error::Closed,
        Error::ObservationLost,
        Error::WrongDesktop,
        Error::NotForeground,
        Error::OutsideTarget,
        Error::StaleInput,
        Error::CleanupPending,
        Error::ForeignInput(1),
    ] {
        let kind = std::mem::discriminant(&error);
        let prepared = observed_move_geometry::<u32>(Err(error), true);
        let calls = Cell::new(0);
        let result = submit_held_move(prepared, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_eq!(std::mem::discriminant(&result.unwrap_err()), kind);
        assert_eq!(calls.get(), 0);
    }
    // A later capture/witness read can use the same error names. It bypasses
    // the geometry-only classifier and must remain terminal, without injection.
    for error in [Error::StateChanged, Error::StaleGeometry] {
        let kind = std::mem::discriminant(&error);
        let result = submit_held_move::<u32, ()>(Err(error), |_| {
            panic!("failed capture preparation must not submit")
        });
        assert_eq!(std::mem::discriminant(&result.unwrap_err()), kind);
    }
}

#[test]
fn submission_success_or_failure_is_reported_once_and_never_becomes_pending() {
    let calls = Cell::new(0);
    let result = submit_held_move(observed_move_geometry(Ok(37), true), |value| {
        assert_eq!(value, 37);
        calls.set(calls.get() + 1);
        Ok(())
    });
    assert!(matches!(result, Ok(Some(()))));
    assert_eq!(calls.get(), 1);

    for error in [
        Error::StateChanged,
        Error::StaleGeometry,
        Error::InputRejected,
    ] {
        let kind = std::mem::discriminant(&error);
        calls.set(0);
        let result = submit_held_move(Ok(Some(41)), |value| {
            assert_eq!(value, 41);
            calls.set(calls.get() + 1);
            Err::<(), _>(error)
        });
        assert_eq!(std::mem::discriminant(&result.unwrap_err()), kind);
        assert_eq!(
            calls.get(),
            1,
            "never replay an attempted native submission"
        );
    }
}

fn client_area() -> crate::Rect {
    crate::Rect {
        left: -200,
        top: -100,
        right: 100,
        bottom: 200,
    }
}

#[test]
fn system_route_rejects_original_outside_intent_without_submission() {
    let client = client_area();
    let route = system_drag::CaptureRoute::System(HWND::default());
    for (x, y) in [(-201, 50), (100, 50), (0, -101), (0, 200), (130, 240)] {
        for bounds in [
            HeldPointerBounds::Exact,
            HeldPointerBounds::OrdinaryClient,
            HeldPointerBounds::OrdinaryWindow,
        ] {
            let prepared =
                routed_motion_point(route, false, client, client, POINT { x, y }, bounds);
            let calls = Cell::new(0);
            let result = submit_held_move(prepared.map(Some), |_| {
                calls.set(calls.get() + 1);
                Ok(())
            });
            assert!(matches!(result, Err(Error::OutsideTarget)));
            assert_eq!(
                calls.get(),
                0,
                "outside intent must not become an edge MOVE"
            );
        }
    }
    // Both inclusive negative edges and the final in-client pixel remain exact.
    for (x, y) in [(-200, -100), (99, 199)] {
        let prepared = routed_motion_point(
            route,
            false,
            client,
            client,
            POINT { x, y },
            HeldPointerBounds::OrdinaryClient,
        );
        let calls = Cell::new(0);
        let result = submit_held_move(prepared.map(Some), |point| {
            assert_eq!((point.x, point.y), (x, y));
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(result, Ok(Some(()))));
        assert_eq!(calls.get(), 1);
    }
}

#[test]
fn ordinary_clamping_and_exact_native_resize_remain_distinct() {
    let client = client_area();
    for route in [
        system_drag::CaptureRoute::None,
        system_drag::CaptureRoute::Scoped,
    ] {
        for (requested, expected) in [
            ((-201, 50), (-200, 50)),
            ((100, 50), (99, 50)),
            ((0, -101), (0, -100)),
            ((0, 200), (0, 199)),
            ((130, 240), (99, 199)),
            ((-100, 30), (-100, 30)),
        ] {
            let raw = POINT {
                x: requested.0,
                y: requested.1,
            };
            let clamped = routed_motion_point(
                route,
                false,
                client,
                client,
                raw,
                HeldPointerBounds::OrdinaryClient,
            )
            .unwrap();
            assert_eq!((clamped.x, clamped.y), expected);
            let receipt = submit_held_move(Ok(Some(clamped)), |point| {
                Ok(ScreenPoint {
                    x: point.x,
                    y: point.y,
                })
            })
            .unwrap();
            assert_eq!(
                receipt,
                Some(ScreenPoint {
                    x: expected.0,
                    y: expected.1
                })
            );
            assert_eq!(
                HeldPointerMove::from_submission(receipt),
                HeldPointerMove::Applied
            );
            let exact =
                routed_motion_point(route, false, client, client, raw, HeldPointerBounds::Exact)
                    .unwrap();
            assert_eq!((exact.x, exact.y), requested);
        }
    }
    // Exact outside positions are subsequently authorized only by real scoped
    // capture; this helper alone does not grant outside-client input.
}

#[test]
fn current_system_capture_cannot_use_an_ordinary_fallback_or_downgrade_after_handoff() {
    let client = client_area();
    let requested = POINT { x: 120, y: 50 };
    let ordinary = routed_motion_point(
        system_drag::CaptureRoute::Scoped,
        false,
        client,
        client,
        requested,
        HeldPointerBounds::OrdinaryClient,
    )
    .unwrap();
    assert_eq!((ordinary.x, ordinary.y), (99, 50));
    // The actual capture decision supplies System, not a previously sampled
    // ordinary route. The same raw intent cannot inherit the earlier fallback.
    assert!(matches!(
        routed_motion_point(
            system_drag::CaptureRoute::System(HWND::default()),
            false,
            client,
            client,
            requested,
            HeldPointerBounds::OrdinaryClient,
        ),
        Err(Error::OutsideTarget)
    ));
    for route in [
        system_drag::CaptureRoute::None,
        system_drag::CaptureRoute::Scoped,
    ] {
        for bounds in [
            HeldPointerBounds::Exact,
            HeldPointerBounds::OrdinaryClient,
            HeldPointerBounds::OrdinaryWindow,
        ] {
            assert!(matches!(
                routed_motion_point(route, true, client, client, POINT { x: 0, y: 0 }, bounds),
                Err(Error::OutsideTarget)
            ));
        }
    }
}

#[test]
fn thread_drag_owner_classifies_source_and_sibling_states_uniformly() {
    let sibling = HWND(0x4242 as *mut _);
    for (owner, active, source, source_move, is_sib, hwnd) in [
        (
            ThreadDragOwner::SourceMove { native_loop: true },
            true,
            true,
            true,
            false,
            None,
        ),
        (
            ThreadDragOwner::SourceMove { native_loop: false },
            true,
            true,
            true,
            false,
            None,
        ),
        (
            ThreadDragOwner::SourcePending,
            false,
            true,
            false,
            false,
            None,
        ),
        (
            ThreadDragOwner::SiblingActive(sibling),
            true,
            false,
            false,
            true,
            Some(sibling),
        ),
        (
            ThreadDragOwner::SiblingPending(sibling),
            false,
            false,
            false,
            true,
            Some(sibling),
        ),
    ] {
        assert_eq!(owner.is_active(), active);
        assert_eq!(owner.is_source(), source);
        assert_eq!(owner.is_source_move(), source_move);
        assert_eq!(owner.is_sibling(), is_sib);
        assert_eq!(owner.sibling_hwnd(), hwnd);
    }
}
