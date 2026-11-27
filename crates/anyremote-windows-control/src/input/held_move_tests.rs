//! Exercise the public try path's real preparation/submission boundaries. The
//! injection callback records calls only; no native input or desktop is used.
use super::*;
use std::cell::Cell;

#[test]
fn only_opted_in_geometry_observation_can_wait_without_submission() {
    for error in [Error::StateChanged, Error::StaleGeometry] {
        let prepared = observed_move_geometry::<u32>(Err(error), true);
        let calls = Cell::new(0);
        let result = submit_held_move(prepared, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(matches!(result, Ok(HeldPointerMove::AwaitingObservation)));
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
        let result = submit_held_move::<u32>(Err(error), |_| {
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
    assert!(matches!(result, Ok(HeldPointerMove::Applied)));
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
            Err(error)
        });
        assert_eq!(std::mem::discriminant(&result.unwrap_err()), kind);
        assert_eq!(
            calls.get(),
            1,
            "never replay an attempted native submission"
        );
    }
}
