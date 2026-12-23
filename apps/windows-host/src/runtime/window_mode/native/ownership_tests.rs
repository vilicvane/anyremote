use super::*;

fn rect(values: [i32; 4]) -> Rect {
    Rect {
        left: values[0],
        top: values[1],
        right: values[2],
        bottom: values[3],
    }
}

fn maximized() -> Observation {
    // Geometry, rcNormal, flags and revisions from the self-owned private-
    // desktop probe (hidden-placement-probe-01); identities are model-local.
    Observation {
        window: rect([-13, -13, 3853, 2077]),
        client: rect([0, 45, 3840, 2064]),
        dpi: 192,
        monitor_dpi: 192,
        visible: true,
        enabled: true,
        device: [1; 32],
        mode: WindowMode::Maximized,
        identity: [1, 2, 3, 4, 0],
        revisions: [1, 1, 2],
        monitor: rect([0, 0, 3840, 2160]),
        work: rect([0, 0, 3840, 2064]),
        placement: Placement {
            flags: 2,
            show_command: 3,
            minimum: [-1, -1],
            maximum: [-1, -1],
            normal: rect([180, 170, 820, 650]),
            window_id: 1,
        },
    }
}

#[test]
fn same_dpi_requires_full_native_placement_even_when_tracker_geometry_is_unchanged() {
    let before = maximized();
    assert!(before.matches_display_restoration(&before));
    let mut after = before;
    after.revisions[2] += 1;
    assert!(after.matches_display_restoration(&before));
    for mode in [WindowMode::Maximized, WindowMode::Minimized] {
        let mut before = before;
        before.mode = mode;
        before.placement.show_command = if mode == WindowMode::Maximized { 3 } else { 2 };
        let mut after = before;
        after.placement.normal = rect([197, 189, 933, 729]);
        assert!(!after.matches_display_restoration(&before));
        after = before;
        after.placement.flags ^= WPF_RESTORETOMAXIMIZED.0;
        assert!(!after.matches_display_restoration(&before));
        after = before;
        after.revisions[0] += 2;
        assert!(!after.matches_display_restoration(&before));
    }
}

#[test]
fn real_dpi_transition_can_change_geometry_but_not_hidden_placement() {
    let before = maximized();
    let mut after = before;
    after.dpi = 96;
    after.monitor_dpi = 96;
    after.window = rect([-7, -7, 3847, 2071]);
    after.client = rect([0, 23, 3840, 2064]);
    after.revisions[0] += 1;
    after.revisions[1] += 1;
    assert!(after.matches_display_restoration(&before));
    for field in 0..4 {
        let mut changed = after;
        match field {
            0 => changed.placement.normal.right += 1,
            1 => changed.placement.flags ^= WPF_RESTORETOMAXIMIZED.0,
            2 => changed.placement.minimum[0] += 1,
            _ => changed.placement.maximum[0] += 1,
        }
        assert!(!changed.matches_display_restoration(&before));
    }
    after.monitor_dpi = before.monitor_dpi;
    assert!(!after.matches_display_restoration(&before));
}

#[test]
fn normal_dpi_geometry_requires_exact_workspace_offset_and_unchanged_restore_intent() {
    let mut before = maximized();
    before.mode = WindowMode::Normal;
    before.placement.show_command = 4;
    before.placement.flags = 0;
    before.window = before.placement.normal;
    before.client = rect([193, 215, 807, 637]);
    let mut after = before;
    after.dpi = 96;
    after.monitor_dpi = 96;
    after.window = rect([180, 170, 500, 410]);
    after.client = rect([187, 193, 493, 403]);
    after.placement.normal = after.window;
    after.revisions[1] += 1;
    assert!(after.matches_display_restoration(&before));
    after.placement.normal.left += 1;
    assert!(!after.matches_display_restoration(&before));
    after.placement.normal = after.window;
    after.placement.flags = WPF_RESTORETOMAXIMIZED.0;
    assert!(!after.matches_display_restoration(&before));
}

#[test]
fn settled_state_ignores_trailing_revisions_and_expected_mode_tracks_restore_flag() {
    let before = maximized();
    let mut after = before;
    after.revisions = [9, 10, 11];
    assert!(after.same_settled_state(&before));
    after.window.right += 1;
    assert!(!after.same_settled_state(&before));

    assert_eq!(
        Action::Mode(WindowModeAction::Minimize).expected_mode(before),
        Some(WindowMode::Minimized)
    );
    assert_eq!(
        Action::Mode(WindowModeAction::ShowNormal).expected_mode(before),
        Some(WindowMode::Normal)
    );
    let mut min_to_max = before;
    min_to_max.mode = WindowMode::Minimized;
    min_to_max.placement.flags = WPF_RESTORETOMAXIMIZED.0;
    assert_eq!(
        Action::Mode(WindowModeAction::Restore).expected_mode(min_to_max),
        Some(WindowMode::Maximized)
    );
    min_to_max.placement.flags = 0;
    assert_eq!(
        Action::Mode(WindowModeAction::Restore).expected_mode(min_to_max),
        Some(WindowMode::Normal)
    );
}
