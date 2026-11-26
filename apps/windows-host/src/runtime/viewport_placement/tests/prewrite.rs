use super::*;

#[test]
fn hidden_native_mode_conflict_cannot_be_adopted_by_an_unwritten_geometry_read() {
    let mut model = PlacementModel::new(original()).unwrap();
    model.begin_scale(original(), 144).unwrap();
    assert_eq!(
        model.record_unwritten(adapted(), false).unwrap(),
        ResizePreparation::PreservedExternal
    );
    assert_eq!(model.managed, original());
    assert_eq!(model.original, original());
    assert!(
        model.scale.is_some(),
        "mode mismatch does not confirm the scale"
    );
    assert!(model.resize.is_none());
    assert_eq!(
        model.record_unwritten(adapted(), true).unwrap(),
        ResizePreparation::PreservedExternal
    );
    assert_eq!(model.freeze(adapted()), RestoreStatus::PreservedExternal);
    assert_eq!(
        model.decide(original()).unwrap(),
        Decision::Status(RestoreStatus::PreservedExternal)
    );
}

#[test]
fn scale_admission_preserves_a_stable_change_after_begin_update_without_new_markers() {
    for changed_position in [false, true] {
        let mut model = PlacementModel::new(original()).unwrap();
        model.begin_update(original()).unwrap();
        let mut external = original();
        if changed_position {
            for rect in [&mut external.geometry.window, &mut external.geometry.client] {
                rect.top += 40;
                rect.bottom += 40;
            }
            external.position_revision += 1;
        } else {
            external.position_revision += 2; // observed move away and back
        }
        assert_eq!(
            model.begin_scale(external, 192).unwrap(),
            ResizePreparation::PreservedExternal
        );
        assert!(model.scale.is_none());
        assert!(model.resize.is_none());
        assert_eq!(model.managed, original());
        assert_eq!(model.original, original());
        assert_eq!(
            model.prepare_resize(external, [1768, 1362]).unwrap(),
            ResizePreparation::PreservedExternal,
            "the same request cannot proceed with a geometry write"
        );
        assert!(model.resize.is_none());
        assert_eq!(model.freeze(external), RestoreStatus::PreservedExternal);
        assert_eq!(
            model.decide(original()).unwrap(),
            Decision::Status(RestoreStatus::PreservedExternal)
        );
    }
    let mut model = PlacementModel::new(original()).unwrap();
    let mut unchanged = original();
    unchanged.input_revision += 10;
    assert_eq!(
        model.begin_scale(unchanged, 192).unwrap(),
        ResizePreparation::Prepared
    );
    assert_eq!(model.scale.unwrap().before, unchanged);
    assert!(model.resize.is_none());
}

#[test]
fn scale_preservation_does_not_hide_prior_write_or_invalid_admission() {
    for guard in 0..5 {
        let mut model = PlacementModel::new(original()).unwrap();
        let mut current = original();
        let mut dpi = 192;
        match guard {
            0 => {
                model.begin_scale(original(), 144).unwrap();
            }
            1 => {
                model.prepare_resize(original(), [600, 400]).unwrap();
            }
            2 => dpi = 0,
            3 => current.minimized = true,
            _ => {
                model.freeze(original());
            }
        }
        assert!(model.begin_scale(current, dpi).is_err());
        assert!(!model.unwritten_external);
        assert!(!model.preserve_external);
        assert_eq!(model.scale.is_some(), guard == 0);
        assert_eq!(model.resize.is_some(), guard == 1);
    }
}

#[test]
fn prewrite_owned_scale_and_unattributed_shift_have_distinct_outcomes() {
    // The initial rectangles/work area are the read-only 21/37 field facts.
    // The doubled and shifted rectangles are deliberate model inputs, not
    // a claim that the field failure was caused by Windows moving the APP.
    for (left, top, shifted) in [(120, 100, false), (605, 906, true)] {
        let mut initial = original();
        initial.bounds = Rect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        initial.work = Rect {
            bottom: 2112,
            ..initial.bounds
        };
        initial.geometry.window = Rect {
            left,
            top,
            right: left + 900,
            bottom: top + 720,
        };
        initial.geometry.client = Rect {
            left: left + 8,
            top: top + 31,
            right: left + 892,
            bottom: top + 712,
        };
        let mut model = PlacementModel::new(initial).unwrap();
        model.begin_scale(initial, 192).unwrap();
        let mut current = initial;
        let current_top = if shifted { 2112 - 1440 } else { top };
        current.geometry.window = Rect {
            left,
            top: current_top,
            right: left + 1800,
            bottom: current_top + 1440,
        };
        current.geometry.client = Rect {
            left: left + 16,
            top: current_top + 62,
            right: left + 1784,
            bottom: current_top + 1424,
        };
        current.geometry.dpi = 192;
        current.display.dpi = 192;
        current.position_revision += 1;
        current.layout_revision += 1;
        let outcome = model.prepare_resize(current, [1768, 1362]).unwrap();
        assert_eq!(model.original, initial);
        if shifted {
            assert_eq!(outcome, ResizePreparation::PreservedExternal);
            assert_eq!(model.managed, initial);
            assert!(model.resize.is_none());
            assert!(
                model.scale.is_some(),
                "unconfirmed display intent is retained"
            );
            assert_eq!(model.record_unwritten(current, true).unwrap(), outcome);
            assert_eq!(model.freeze(current), RestoreStatus::PreservedExternal);
            assert_eq!(
                model.decide(initial).unwrap(),
                Decision::Status(RestoreStatus::PreservedExternal)
            );
        } else {
            assert_eq!(outcome, ResizePreparation::Prepared);
            assert_eq!(model.managed, current);
            assert!(model.resize.is_some());
            assert!(model.scale.is_none());
        }
    }
}

#[test]
fn unwritten_conflict_is_sticky_until_a_new_explicit_request() {
    let mut model = PlacementModel::new(original()).unwrap();
    model.begin_scale(original(), 144).unwrap();
    let mut external = adapted();
    external.geometry.window.top += 20;
    external.geometry.window.bottom += 20;
    external.geometry.client.top += 20;
    external.geometry.client.bottom += 20;
    external.position_revision += 1;
    assert_eq!(
        model.prepare_resize(external, [600, 400]).unwrap(),
        ResizePreparation::PreservedExternal
    );
    // Returning to the old anchor during Settle does not retroactively own
    // either the move or the pending scale for this request.
    assert_eq!(
        model.record_unwritten(adapted(), true).unwrap(),
        ResizePreparation::PreservedExternal
    );
    assert_eq!(model.managed, original());
    assert!(model.scale.is_some());
    assert!(model.resize.is_none());
    assert!(model.record_applied(adapted()).is_err());

    model.begin_update(external).unwrap();
    assert_eq!(
        model.prepare_resize(external, [600, 400]).unwrap(),
        ResizePreparation::Prepared
    );
    assert_eq!(model.original, original());
    assert!(
        model.preserve_external,
        "new intent does not recover old rollback rights"
    );
    let resized = resized(external, 20);
    model.resize_completed(ResizeCompletion::Succeeded, Some(resized.geometry));
    assert!(
        model.scale.is_none(),
        "old unattributed geometry marker is not reused"
    );
    model.record_applied(resized).unwrap();
    assert_eq!(model.freeze(resized), RestoreStatus::PreservedExternal);
}

#[test]
fn a_new_explicit_same_display_request_can_resize_without_restoring_external_move() {
    let mut model = PlacementModel::new(original()).unwrap();
    let mut external = original();
    for rect in [&mut external.geometry.window, &mut external.geometry.client] {
        rect.left += 30;
        rect.right += 30;
    }
    external.position_revision += 1;
    assert_eq!(
        model.record_unwritten(external, true).unwrap(),
        ResizePreparation::PreservedExternal
    );
    model.begin_update(external).unwrap();
    let actual = resized(external, 20);
    assert_eq!(
        model.prepare_resize(external, client_size(actual)).unwrap(),
        ResizePreparation::Prepared
    );
    model.resize_completed(ResizeCompletion::Succeeded, Some(actual.geometry));
    model.record_applied(actual).unwrap();
    assert_eq!(model.original, original());
    assert_eq!(model.freeze(actual), RestoreStatus::PreservedExternal);
    assert_eq!(
        model.decide(original()).unwrap(),
        Decision::Status(RestoreStatus::PreservedExternal)
    );
}

#[test]
fn unwritten_geometry_and_revision_conflicts_are_preserved_but_input_hints_are_not() {
    for change in 0..7 {
        let mut model = PlacementModel::new(original()).unwrap();
        let mut current = original();
        match change {
            0 => current.geometry.window.right += 20,
            1 => current.position_revision += 2, // observed move away/back
            2 => current.layout_revision += 2,   // observed resize away/back
            3 => current.display.device[0] += 1,
            4 => current.work.bottom -= 20,
            5 => current.maximized = true,
            _ => current.input_revision += 50,
        }
        let result = model.record_unwritten(current, true).unwrap();
        assert_eq!(
            result,
            if change == 6 {
                ResizePreparation::Prepared
            } else {
                ResizePreparation::PreservedExternal
            }
        );
        assert!(model.resize.is_none());
        assert_eq!(model.original, original());
        assert_eq!(
            model.managed,
            if change == 6 { current } else { original() }
        );
    }
}

#[test]
fn unwritten_preservation_cannot_hide_a_pending_write_or_invalid_window() {
    let mut model = PlacementModel::new(original()).unwrap();
    assert_eq!(
        model.prepare_resize(original(), [600, 400]).unwrap(),
        ResizePreparation::Prepared
    );
    assert!(model.record_unwritten(original(), true).is_err());
    assert!(model.resize.is_some());
    for hidden in [false, true] {
        let mut model = PlacementModel::new(original()).unwrap();
        let mut current = original();
        current.visible = !hidden;
        current.minimized = !hidden;
        assert!(model.record_unwritten(current, true).is_err());
        assert!(!model.preserve_external);
        assert!(model.resize.is_none());
    }
}
