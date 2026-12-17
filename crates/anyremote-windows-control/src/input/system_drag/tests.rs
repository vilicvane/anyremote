use super::*;

fn hwnd(value: usize) -> HWND {
    HWND(value as _)
}

#[test]
fn an_outside_sample_cannot_release_at_the_last_native_move() {
    for route in [Route::MotionOnly, Route::Ready] {
        let mut position = ReceiverPosition::submitted(true);
        position.park(route).unwrap();
        position.park(route).unwrap();
        assert!(matches!(
            position.require_landing(),
            Err(Error::OutsideTarget)
        ));
        // A new tracker observation alone has no submitted return pixel.
        assert!(matches!(
            position.park(Route::AwaitingEvidence),
            Err(Error::StateChanged)
        ));
        assert!(position.require_landing().is_err());
        position = ReceiverPosition::submitted(true);
        assert!(position.require_landing().is_ok());
    }
}

#[test]
fn an_unwitnessed_transition_does_not_park_an_existing_press() {
    let mut position = ReceiverPosition::submitted(false);
    assert!(matches!(
        position.park(Route::AwaitingEvidence),
        Err(Error::StateChanged)
    ));
    assert!(position == ReceiverPosition::BeforeMove);
}

#[test]
fn family_removal_preserves_only_the_current_root_route() {
    for capture in [CaptureRoute::None, CaptureRoute::Scoped] {
        assert!(retain_root_press(capture, false, |_| panic!("no system receiver")).is_ok());
        assert!(matches!(
            retain_root_press(capture, true, |_| panic!("lost receiver")),
            Err(Error::OutsideTarget)
        ));
    }
    let receiver = hwnd(3);
    for bound in [false, true] {
        for observed in [Route::Ready, Route::MotionOnly, Route::AwaitingEvidence] {
            let mut reads = 0;
            retain_root_press(CaptureRoute::System(receiver), bound, |actual| {
                assert_eq!(actual, receiver);
                reads += 1;
                Ok(observed)
            })
            .unwrap();
            assert_eq!(reads, 1);
            assert_eq!(observed.require_up().is_ok(), observed == Route::Ready);
        }
        assert!(matches!(
            retain_root_press(CaptureRoute::System(receiver), bound, |_| Err(
                Error::OutsideTarget
            )),
            Err(Error::OutsideTarget)
        ));
    }
}

#[test]
fn ordinary_capture_and_ended_capture_preserve_owned_release_routes() {
    let root = hwnd(1);
    let child = hwnd(2);
    let none = HWND::default();
    let mut reads = 0;
    assert_eq!(
        capture_route([none, none], |_| {
            reads += 1;
            Ok(false)
        })
        .unwrap(),
        CaptureRoute::None
    );
    assert_eq!(reads, 0, "no receiver work without capture");
    for captures in [
        [root, root],
        [child, child],
        [root, none],
        [none, child],
        [root, child],
    ] {
        assert_eq!(
            capture_route(captures, |h| Ok(h == root || h == child)).unwrap(),
            CaptureRoute::Scoped
        );
    }
    assert!(Route::Ready.require_up().is_ok());
}

#[test]
fn detached_broker_fallback_activates_only_when_win32_queues_report_no_capture() {
    let root = hwnd(1);
    let broker = hwnd(9);
    let none = HWND::default();

    assert_eq!(
        capture_route_with_broker([none, none], || Some(broker), |h| Ok(h == root)).unwrap(),
        CaptureRoute::System(broker)
    );
    assert_eq!(
        capture_route_with_broker([none, none], || None, |h| Ok(h == root)).unwrap(),
        CaptureRoute::None
    );
    assert_eq!(
        capture_route_with_broker(
            [root, root],
            || panic!("scoped capture must not query detached broker"),
            |h| Ok(h == root)
        )
        .unwrap(),
        CaptureRoute::Scoped
    );
}

#[test]
fn foreign_capture_never_becomes_an_ordinary_owned_up() {
    let root = hwnd(1);
    let receiver = hwnd(3);
    let other = hwnd(4);
    let none = HWND::default();
    assert_eq!(
        capture_route([receiver, receiver], |h| Ok(h == root)).unwrap(),
        CaptureRoute::System(receiver)
    );
    for captures in [
        [receiver, root],
        [root, receiver],
        [receiver, none],
        [none, receiver],
        [receiver, other],
    ] {
        assert!(matches!(
            capture_route(captures, |h| Ok(h == root)),
            Err(Error::OutsideTarget)
        ));
    }
    assert!(matches!(
        capture_route([root, root], |_| Err(Error::StaleTarget)),
        Err(Error::StaleTarget)
    ));
}

#[test]
fn pending_evidence_is_not_a_successful_up_or_an_injection() {
    let mut calls = 0;
    let mut attempt = |route: Route| -> Result<(), Error> {
        route.require_up()?;
        calls += 1;
        Ok(())
    };
    assert!(matches!(
        attempt(Route::AwaitingEvidence),
        Err(Error::CleanupPending)
    ));
    let mut confirmed = false;
    let motion = witnessed_route(witness::Observation::SourceCaptured, &mut confirmed).unwrap();
    assert_eq!(motion, Route::MotionOnly);
    assert!(!confirmed);
    assert!(matches!(attempt(motion), Err(Error::CleanupPending)));
    assert!(attempt(Route::Ready).is_ok());
    assert_eq!(
        calls, 1,
        "UP cannot wait/replay or inject on uncertain evidence"
    );
}

#[test]
fn same_root_is_not_enough_after_the_cursor_leaves_our_last_submitted_pixel() {
    let submitted = POINT { x: -380, y: 240 };
    assert!(same_position(submitted, submitted, true));
    assert!(!same_position(submitted, submitted, false));
    for current in [POINT { x: -379, y: 240 }, POINT { x: -380, y: 241 }] {
        assert!(!same_position(current, submitted, true));
    }
}

#[test]
fn physical_up_can_end_a_witnessed_source_drag_over_a_non_target_pixel() {
    let cursor = POINT { x: 454, y: 181 };
    let endpoint = ScreenPoint { x: 454, y: 181 };
    let mut confirmed = false;
    assert_eq!(
        witnessed_route(witness::Observation::SourceCaptured, &mut confirmed).unwrap(),
        Route::MotionOnly
    );
    assert!(
        !confirmed,
        "ending the press does not certify a drop target"
    );
    assert!(source_release(true, Some(endpoint), cursor, true).is_ok());
    for (moved, point, source) in [
        (false, Some(endpoint), true),
        (true, None, true),
        (true, Some(ScreenPoint { x: 453, ..endpoint }), true),
        (true, Some(endpoint), false),
    ] {
        assert!(source_release(moved, point, cursor, source).is_err());
    }
    assert!(Route::AwaitingEvidence.require_up().is_err());
}

#[test]
fn ended_system_handoff_can_only_finish_in_the_original_foreground_root() {
    let root = hwnd(1);
    let child = hwnd(2);
    let other_authorized_root = hwnd(3);
    let receiver = hwnd(4);
    let none = HWND::default();
    for captures in [[none, none], [root, root], [child, child], [root, none]] {
        assert!(
            ended_route(
                true,
                witness::Observation::Ended,
                root,
                root,
                captures,
                |capture| Ok(capture == root || capture == child)
            )
            .is_ok()
        );
    }
    // A later completed drag can leave LEFT held while foreground changes to
    // another authorized window. Scope membership alone cannot permit this UP.
    assert!(matches!(
        ended_route(
            true,
            witness::Observation::Ended,
            root,
            other_authorized_root,
            [none, none],
            |_| Ok(true)
        ),
        Err(Error::NotForeground)
    ));
    for capture in [other_authorized_root, receiver] {
        assert!(matches!(
            ended_route(
                true,
                witness::Observation::Ended,
                root,
                root,
                [capture, capture],
                |value| Ok(value == root || value == child)
            ),
            Err(Error::OutsideTarget)
        ));
    }
    assert!(matches!(
        ended_route(
            true,
            witness::Observation::Ended,
            root,
            root,
            [child, child],
            |_| Err(Error::StaleTarget)
        ),
        Err(Error::StaleTarget)
    ));
}

#[test]
fn missing_capture_without_witnessed_end_does_not_complete_or_inject() {
    let root = hwnd(1);
    let mut submitted = 0;
    for observation in [
        witness::Observation::Pending,
        witness::Observation::InTarget,
        witness::Observation::Invalid,
    ] {
        let result = ended_route(true, observation, root, root, [HWND::default(); 2], |_| {
            Ok(true)
        });
        if result.is_ok() {
            submitted += 1;
        }
        assert!(result.is_err());
    }
    assert_eq!(submitted, 0);
}

#[test]
fn receiver_binding_and_later_end_cannot_retroactively_confirm_a_handoff() {
    let root = hwnd(1);
    let mut confirmed = false;
    assert_eq!(
        witnessed_route(witness::Observation::Pending, &mut confirmed).unwrap(),
        Route::AwaitingEvidence
    );
    assert!(!confirmed);
    assert!(matches!(
        witnessed_route(witness::Observation::Ended, &mut confirmed),
        Err(Error::OutsideTarget)
    ));
    assert!(!confirmed);
    assert!(matches!(
        ended_route(
            confirmed,
            witness::Observation::Ended,
            root,
            root,
            [HWND::default(); 2],
            |_| Ok(true)
        ),
        Err(Error::OutsideTarget)
    ));

    // A separate press which really reached InTarget may later finish. The
    // witness's terminal state cannot produce InTarget for the ended press.
    let mut confirmed = false;
    assert_eq!(
        witnessed_route(witness::Observation::InTarget, &mut confirmed).unwrap(),
        Route::Ready
    );
    assert!(confirmed);
    assert_eq!(
        witnessed_route(witness::Observation::Pending, &mut confirmed).unwrap(),
        Route::AwaitingEvidence
    );
    assert!(
        ended_route(
            confirmed,
            witness::Observation::Ended,
            root,
            root,
            [HWND::default(); 2],
            |_| Ok(true)
        )
        .is_ok()
    );
    assert!(matches!(
        ended_route(
            confirmed,
            witness::Observation::Invalid,
            root,
            root,
            [HWND::default(); 2],
            |_| Ok(true)
        ),
        Err(Error::OutsideTarget)
    ));
}

#[test]
fn one_drained_batch_must_still_be_in_target_to_confirm_the_press() {
    // The witness drains the full callback batch before returning. START,
    // ENTER then LEAVE is Pending; ENTER then COMPLETE is Ended; completion
    // followed by capture/another START is Invalid. None proves a live route.
    for last in [
        witness::Observation::Pending,
        witness::Observation::Ended,
        witness::Observation::Invalid,
    ] {
        let mut confirmed = false;
        let _ = witnessed_route(last, &mut confirmed);
        assert!(!confirmed);
        let root = hwnd(1);
        assert!(
            ended_route(
                confirmed,
                witness::Observation::Ended,
                root,
                root,
                [HWND::default(); 2],
                |_| Ok(true)
            )
            .is_err()
        );
    }
}
