use super::*;

const DESKTOP: KeyMode = KeyMode {
    desktop: true,
    hook: true,
};
const APP: KeyMode = KeyMode {
    desktop: false,
    hook: true,
};
const CHORD: Modifiers = Modifiers {
    win: true,
    control: true,
    alt_shift: false,
};
const WIN: usize = 0x5b;
const CTRL: usize = 0x11;
const LEFT: usize = 0x25;
const RIGHT: usize = 0x27;

fn key(message: u32, vk: usize, flags: isize, time: u32) -> Message {
    Message(message, WPARAM(vk), LPARAM(flags), time)
}
fn down(vk: usize, time: u32) -> Message {
    key(WM_KEYDOWN, vk, 1, time)
}
fn up(vk: usize, time: u32) -> Message {
    key(WM_KEYUP, vk, 0xc0000001, time)
}
fn route(
    prefix: &mut Prefix,
    input: Message,
    mode: KeyMode,
    mods: Modifiers,
    seen: bool,
) -> Option<Vec<usize>> {
    prefix
        .route(input, mode, mods, false, |_, _| seen)
        .map(|list| {
            list.into_iter()
                .flatten()
                .map(|held| held.first.1.0)
                .collect()
        })
}

#[test]
fn a_local_switch_keeps_both_prefixes_arrow_repeats_and_releases_off_the_remote() {
    for order in [[WIN, CTRL], [CTRL, WIN]] {
        for releases in [order, [order[1], order[0]]] {
            for arrow in [LEFT, RIGHT] {
                let mut p = Prefix::default();
                for (i, vk) in order.into_iter().enumerate() {
                    assert_eq!(
                        route(&mut p, down(vk, i as u32 + 1), DESKTOP, CHORD, false),
                        None
                    );
                }
                for input in [
                    down(arrow, 3),
                    key(WM_KEYDOWN, arrow, 0x40000001, 4),
                    up(arrow, 5),
                    up(releases[0], 6),
                    up(releases[1], 7),
                ] {
                    assert_eq!(route(&mut p, input, DESKTOP, CHORD, false), None);
                }
                assert_eq!(
                    (p.consumed, p.delivered, p.reserved, p.arrows),
                    (0, 0, 0, 0)
                );
                assert!(p.held.iter().all(Option::is_none));
            }
        }
    }
}

#[test]
fn shell_consumed_arrow_and_window_focus_loss_do_not_leak_late_ups_or_repeats() {
    let mut p = Prefix::default();
    route(&mut p, down(WIN, 1), DESKTOP, CHORD, false);
    route(&mut p, down(CTRL, 2), DESKTOP, CHORD, false);
    assert_eq!(route(&mut p, up(CTRL, 4), DESKTOP, CHORD, true), None); // only the hook saw the arrow
    assert_eq!(route(&mut p, up(WIN, 5), DESKTOP, CHORD, false), None);
    let mut refocused = Prefix::default();
    for vk in [WIN, CTRL, RIGHT] {
        assert_eq!(
            route(
                &mut refocused,
                key(WM_KEYDOWN, vk, 0x40000001, 6),
                DESKTOP,
                CHORD,
                false
            ),
            None
        );
        assert_eq!(
            route(
                &mut refocused,
                up(vk, 7),
                DESKTOP,
                Modifiers::default(),
                false
            ),
            None
        );
    }
    assert_eq!(
        route(
            &mut refocused,
            down(RIGHT, 8),
            DESKTOP,
            Modifiers::default(),
            false
        ),
        Some(vec![])
    );
    assert_eq!(
        route(
            &mut refocused,
            up(RIGHT, 9),
            DESKTOP,
            Modifiers::default(),
            false
        ),
        Some(vec![])
    );
}

#[test]
fn remaining_modifier_after_switch_can_be_part_of_an_ordinary_shortcut() {
    let mut p = Prefix::default();
    route(&mut p, down(CTRL, 1), DESKTOP, CHORD, false);
    route(&mut p, down(WIN, 2), DESKTOP, CHORD, false);
    assert_eq!(route(&mut p, down(LEFT, 3), DESKTOP, CHORD, false), None);
    assert_eq!(route(&mut p, up(WIN, 4), DESKTOP, CHORD, false), None);
    assert_eq!(
        route(&mut p, down(0x43, 5), DESKTOP, Modifiers::default(), false),
        Some(vec![CTRL])
    );
    assert_eq!(
        route(&mut p, up(CTRL, 6), DESKTOP, Modifiers::default(), false),
        Some(vec![])
    );
}

#[test]
fn both_control_sides_remain_distinct_and_ordinary_actions_flush_in_physical_order() {
    let mut p = Prefix::default();
    for event in [
        key(WM_KEYDOWN, CTRL, 0x011d0001, 1),
        down(WIN, 2),
        key(WM_KEYDOWN, CTRL, 0x001d0001, 3),
        key(WM_KEYDOWN, CTRL, 0x411d0003, 4),
    ] {
        assert!(
            p.route(event, DESKTOP, CHORD, false, |_, _| false)
                .is_none()
        );
    }
    let mouse = key(WM_LBUTTONDOWN, 0, 0, 5);
    let saved: Vec<_> = p
        .route(mouse, DESKTOP, CHORD, false, |_, _| false)
        .unwrap()
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(
        saved.iter().map(|e| e.first.modifier()).collect::<Vec<_>>(),
        [8, 1, 4]
    );
    assert_eq!(saved[0].repeats, 3);
    assert_eq!(saved[0].repeat.unwrap().2.0, 0x411d0003);
}

#[test]
fn win_r_mask_preserves_prior_delivered_keys_and_removes_only_its_own_prefix() {
    for mode in [APP, DESKTOP] {
        let mut p = Prefix::default();
        for event in [down(0x5c, 1), key(WM_KEYDOWN, 0x5c, 0x415c0002, 2)] {
            assert!(
                p.route(event, mode, Modifiers::default(), false, |_, _| false)
                    .is_none()
            );
        }
        let flush = p.flush(0);
        assert_eq!(flush[0].unwrap().repeats, 2);
        p.defer(down(WIN, 3));
        assert!(
            p.route(down(0xff, 4), mode, Modifiers::default(), true, |_, _| {
                false
            })
            .is_none()
        );
        assert_eq!((p.consumed, p.delivered), (1, 2));
        assert_eq!(
            route(
                &mut p,
                key(WM_KEYDOWN, WIN, 0x415b0001, 5),
                mode,
                Modifiers::default(),
                false
            ),
            None
        );
        assert_eq!(
            route(&mut p, up(WIN, 6), mode, Modifiers::default(), false),
            None
        );
        assert_eq!(
            route(&mut p, up(0x5c, 7), mode, Modifiers::default(), false),
            Some(vec![])
        );
    }
}

#[test]
fn app_mapping_keeps_its_previous_ctrl_and_win_chord_routing() {
    let mut p = Prefix::default();
    assert_eq!(
        route(&mut p, down(CTRL, 1), APP, CHORD, false),
        Some(vec![])
    );
    assert_eq!(route(&mut p, down(WIN, 2), APP, CHORD, false), Some(vec![]));
    assert_eq!(
        route(&mut p, down(LEFT, 3), APP, CHORD, false),
        Some(vec![])
    );
    let mut reverse = Prefix::default();
    assert_eq!(
        route(&mut reverse, down(WIN, 1), APP, Modifiers::default(), false),
        None
    );
    assert_eq!(
        route(&mut reverse, down(CTRL, 2), APP, CHORD, false),
        Some(vec![WIN])
    );
    assert_eq!(
        route(&mut reverse, down(RIGHT, 3), APP, CHORD, false),
        Some(vec![])
    );
}

#[test]
fn ordinary_taps_and_modified_arrows_keep_their_original_modifiers() {
    for vk in [CTRL, WIN] {
        let mut p = Prefix::default();
        assert_eq!(
            route(&mut p, down(vk, 1), DESKTOP, Modifiers::default(), false),
            None
        );
        assert_eq!(
            route(&mut p, up(vk, 2), DESKTOP, Modifiers::default(), false),
            Some(vec![vk])
        );
    }
    let mut p = Prefix::default();
    route(&mut p, down(CTRL, 1), DESKTOP, CHORD, false);
    route(&mut p, down(WIN, 2), DESKTOP, CHORD, false);
    let shifted = Modifiers {
        alt_shift: true,
        ..CHORD
    };
    assert_eq!(
        route(&mut p, down(LEFT, 3), DESKTOP, shifted, false),
        Some(vec![CTRL, WIN])
    );
    assert_eq!(
        route(&mut p, up(LEFT, 4), DESKTOP, shifted, false),
        Some(vec![])
    );
}

#[test]
fn loss_of_hook_keeps_a_bare_switch_prefix_local_but_allows_an_explicit_chord() {
    let mode = KeyMode {
        desktop: true,
        hook: false,
    };
    let mut p = Prefix::default();
    route(&mut p, down(WIN, 1), mode, CHORD, false);
    route(&mut p, down(CTRL, 2), mode, CHORD, false);
    assert_eq!(route(&mut p, up(WIN, 4), mode, CHORD, false), None);
    assert_eq!(route(&mut p, up(CTRL, 5), mode, CHORD, false), None);
    route(&mut p, down(WIN, 6), mode, CHORD, false);
    route(&mut p, down(CTRL, 7), mode, CHORD, false);
    assert_eq!(
        route(&mut p, down(0x41, 8), mode, CHORD, false),
        Some(vec![WIN, CTRL])
    );
}

#[test]
fn full_desktop_escape_shortcuts_only_fire_in_desktop_mode_with_exact_ctrl_alt() {
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_HOME.0), true, true, true, false, false),
        Some(DesktopEscapeAction::RevealBarOrLauncher)
    );
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_PAUSE.0), true, true, true, false, false),
        Some(DesktopEscapeAction::ExitDesktop)
    );
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_CANCEL.0), true, true, true, false, false),
        Some(DesktopEscapeAction::ExitDesktop)
    );
    // Standalone APP windows and extra modifiers never intercept these chords.
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_HOME.0), false, true, true, false, false),
        None
    );
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_HOME.0), true, true, true, false, true),
        None
    );
    assert_eq!(
        match_desktop_escape_key(usize::from(VK_HOME.0), true, true, false, false, false),
        None
    );
}
