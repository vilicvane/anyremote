use super::*;

fn scale(dpi: u32, revision: u64) -> Scale {
    Scale { dpi, revision }
}

fn restore_submission(state: &mut Restoration, original: u32, current: Scale) -> u64 {
    let RestoreAction::Submit(sequence) = state.restore(scale(original, 0), current).unwrap()
    else {
        panic!("expected a restoration submission");
    };
    sequence
}

#[test]
fn unobserved_hint_must_be_countermanded_even_while_original_scale_is_visible() {
    let mut state = Restoration::default();
    let request = state.requested(192).unwrap();
    state.accepted(request);
    let restore = restore_submission(&mut state, 120, scale(120, 4));
    state.accepted(restore);
    assert_eq!(
        state.restore(scale(120, 0), scale(120, 4)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(scale(120, 0), scale(192, 5)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(scale(120, 0), scale(120, 6)).unwrap(),
        RestoreAction::Complete
    );
    assert!(!state.dirty);
}

#[test]
fn uncertain_submission_stays_pending_without_repeating_or_accepting_new_writes() {
    let mut state = Restoration::default();
    state.requested(192).unwrap();
    restore_submission(&mut state, 144, scale(192, 7));
    // The same state survives a failed native call: no success is fabricated,
    // and no repeated configuration is emitted by cleanup observation.
    assert!(state.requested(144).is_err());
    assert_eq!(
        state.restore(scale(144, 0), scale(144, 7)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(scale(144, 0), scale(192, 8)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(scale(144, 0), scale(144, 9)).unwrap(),
        RestoreAction::Pending
    );
}

#[test]
fn untouched_configuration_is_not_overwritten_when_another_caller_changes_it() {
    let mut state = Restoration::default();
    assert_eq!(
        state.restore(scale(144, 0), scale(144, 1)).unwrap(),
        RestoreAction::Complete
    );
    assert!(state.restore(scale(144, 0), scale(168, 2)).is_err());
    assert!(!state.dirty);
}

#[test]
fn effective_144_is_confirmed_even_when_shell_resource_scale_is_still_100() {
    // Replays managed-05's actual distinction: effective DPI and a fresh frame
    // reached 144 while Shell's resource scale remained 100%. Shell is not an
    // input to controller observation/confirmation or restoration anymore.
    let shell_resource_scale = 100;
    let initial = scale(96, 1);
    let mut state = Restoration::default();
    let request = state.requested(144).unwrap();
    state.accepted(request);
    state.confirm(initial.dpi, scale(144, 2)).unwrap();
    assert_eq!(shell_resource_scale, 100);
    assert!(state.dirty);
    let restore = restore_submission(&mut state, initial.dpi, scale(144, 2));
    state.accepted(restore);
    assert_eq!(
        state.restore(initial, scale(144, 3)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(initial, scale(96, 4)).unwrap(),
        RestoreAction::Complete
    );
}

#[test]
fn confirmed_round_trip_does_not_wait_for_a_driver_noop_notification() {
    let mut state = Restoration::default();
    let larger = state.requested(192).unwrap();
    state.accepted(larger);
    state.confirm(96, scale(192, 2)).unwrap();
    assert!(state.dirty);
    let original = state.requested(96).unwrap();
    state.accepted(original);
    state.confirm(96, scale(96, 3)).unwrap();
    assert!(!state.dirty);
    // Detach can finish at the same native revision as the confirmed frame.
    assert_eq!(
        state.restore(scale(96, 0), scale(96, 3)).unwrap(),
        RestoreAction::Complete
    );
    assert_eq!(state.sequence, original);
}

#[test]
fn unknown_or_superseded_hint_cannot_be_confirmed_by_old_pixels() {
    let mut state = Restoration::default();
    let larger = state.requested(192).unwrap();
    assert!(state.confirm(96, scale(192, 2)).is_err());
    state.accepted(larger);
    assert!(state.confirm(96, scale(96, 2)).is_err());
    // Ordinary updates cannot overwrite an outstanding hint, even if its
    // pixels have not changed yet. Cleanup alone may countermand it.
    assert!(state.requested(96).is_err());
    let restore = restore_submission(&mut state, 96, scale(96, 2));
    state.accepted(larger); // stale success cannot accept the newer restore
    assert!(state.confirm(96, scale(96, 3)).is_err());
    assert_eq!(
        state.restore(scale(96, 0), scale(96, 3)).unwrap(),
        RestoreAction::Pending
    );
    state.accepted(restore);
    assert_eq!(
        state.restore(scale(96, 0), scale(96, 3)).unwrap(),
        RestoreAction::Complete
    );
}

#[test]
fn only_unique_well_formed_interface_lists_are_admitted() {
    assert_eq!(one_interface(&[b'A' as u16, 0, 0]).unwrap(), "A");
    for input in [
        vec![0, 0],
        vec![65, 0],
        vec![65, 0, 66, 0, 0],
        vec![0, 65, 0, 0],
        vec![0xd800, 0, 0],
    ] {
        assert!(one_interface(&input).is_err());
    }
}

#[test]
fn monitor_replacement_cannot_inherit_restoration() {
    let identity = MonitorIdentity {
        interface: "monitor-path".into(),
        instance: "DISPLAY\\identity".into(),
    };
    same_monitor(&identity, &identity).unwrap();
    same_monitor(
        &identity,
        &MonitorIdentity {
            interface: "MONITOR-PATH".into(),
            instance: "display\\IDENTITY".into(),
        },
    )
    .unwrap();
    assert!(
        same_monitor(
            &identity,
            &MonitorIdentity {
                instance: "DISPLAY\\replacement".into(),
                ..identity.clone()
            }
        )
        .is_err()
    );
    assert!(
        same_monitor(
            &identity,
            &MonitorIdentity {
                interface: "replacement-path".into(),
                ..identity.clone()
            }
        )
        .is_err()
    );
}

#[test]
fn original_restoration_baseline_requires_lossless_standard_hint_conversion() {
    for (dpi, percent) in [(96, 100), (120, 125), (144, 150), (192, 200), (480, 500)] {
        assert_eq!(reversible_percent(dpi), Some(percent));
    }
    for dpi in [0, 95, 115, 128, 134, 154, 173, 264, 481, u32::MAX] {
        assert_eq!(reversible_percent(dpi), None);
    }
}

#[test]
fn adjusted_standard_target_is_selected_before_submission_and_confirmed_exactly() {
    assert_eq!(select_dpi(true, 128, 96), Some(120));
    assert_eq!(reversible_percent(128), None);
    for percent in STANDARD_PERCENT {
        let dpi = percent * 96 / 100;
        assert_eq!(select_dpi(true, dpi, 128), Some(dpi));
    }
    for dpi in [0, 95, 481, u32::MAX] {
        assert_eq!(select_dpi(true, dpi, 96), None);
    }
    assert_eq!(select_dpi(true, 132, 96), Some(144)); // equal distance: higher
    assert_eq!(select_dpi(true, 264, 96), Some(288));
    assert_eq!(select_dpi(false, 128, 128), Some(128)); // exact custom: no write
    assert_eq!(select_dpi(false, 144, 128), None); // cannot restore baseline
    assert_eq!(select_dpi(false, 96, 128), None);
    assert_eq!(select_dpi(false, 640, 640), Some(640)); // read-only exact match
    let mut state = Restoration::default();
    let selected = select_dpi(true, 128, 96).unwrap();
    let sequence = state.requested(selected).unwrap();
    state.accepted(sequence);
    // Observation must match the selected standard, not the client's requested
    // DPI or an unexpected OS override. The caller labels this Adjusted.
    assert!(state.confirm(96, scale(128, 2)).is_err());
    assert!(state.dirty);
    state.confirm(96, scale(120, 3)).unwrap();
    assert!(state.dirty);
    let restore = restore_submission(&mut state, 96, scale(120, 3));
    state.accepted(restore);
    assert_eq!(
        state.restore(scale(96, 0), scale(96, 3)).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(scale(96, 0), scale(96, 4)).unwrap(),
        RestoreAction::Complete
    );
}

#[test]
fn exact_custom_observation_can_confirm_and_retire_without_a_scale_write() {
    let original = scale(128, 1);
    assert_eq!(reversible_percent(original.dpi), None);
    assert_eq!(select_dpi(false, 128, 128), Some(128));
    let mut state = Restoration::default();
    state.confirm(original.dpi, original).unwrap();
    assert_eq!(
        state.restore(original, original).unwrap(),
        RestoreAction::Complete
    );
    assert_eq!(state.sequence, 0);
    assert!(!state.dirty);
}

#[test]
fn only_original_effective_dpi_completes_a_confirmed_restoration() {
    let original = scale(100, 1);
    let mut state = Restoration::default();
    let submitted = state.requested(200).unwrap();
    state.accepted(submitted);
    let restoration = restore_submission(&mut state, 100, scale(200, 2));
    state.accepted(restoration);
    let spoofed = Scale {
        dpi: 128,
        revision: 3,
    };
    assert_eq!(
        state.restore(original, spoofed).unwrap(),
        RestoreAction::Pending
    );
    assert_eq!(
        state.restore(original, scale(100, 4)).unwrap(),
        RestoreAction::Complete
    );
}
