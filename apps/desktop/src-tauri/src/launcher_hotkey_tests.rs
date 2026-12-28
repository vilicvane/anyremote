use super::{Decision, KeyState};

#[test]
fn shortcut_consumes_one_press_and_its_release_without_repeating() {
    let mut state = KeyState::new(false);
    assert_eq!(state.handle(true, true), Decision::Capture);
    assert_eq!(state.handle(true, true), Decision::Suppress);
    assert_eq!(state.handle(false, true), Decision::Activate);
    // Activation may change what later events this desktop hook sees.
    // A new full Win+R must work even if the previous Win-up was unobserved.
    assert_eq!(state.handle(true, true), Decision::Capture);
    assert_eq!(state.handle(false, true), Decision::Activate);
    assert_eq!(state.handle(false, false), Decision::Pass);
}

#[test]
fn releasing_win_first_waits_for_the_held_r_and_consumes_its_repeats() {
    let mut state = KeyState::new(false);
    assert_eq!(state.handle(true, true), Decision::Capture);
    // Releasing Win before R must not leak a repeating R into the launcher.
    assert_eq!(state.handle(true, false), Decision::Suppress);
    assert_eq!(state.handle(true, false), Decision::Suppress);
    assert_eq!(state.handle(false, false), Decision::Activate);
    assert_eq!(state.handle(true, false), Decision::Pass);
    assert_eq!(state.handle(false, false), Decision::Pass);
}

#[test]
fn ordinary_r_and_modified_chords_are_not_captured_mid_press() {
    let mut state = KeyState::new(false);
    assert_eq!(state.handle(true, false), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Pass);
    assert_eq!(state.handle(false, true), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Capture);
}

#[test]
fn starting_while_r_is_already_held_waits_for_the_next_press() {
    let mut state = KeyState::new(true);
    assert_eq!(state.handle(true, true), Decision::Pass);
    assert_eq!(state.handle(false, true), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Capture);
}

#[test]
fn active_shortcut_updates_plain_win_prefix_tracking() {
    use crate::settings::{MOD_ALT, MOD_WIN, ParsedShortcut};

    super::set_active_shortcut(Some(ParsedShortcut {
        modifiers: MOD_WIN,
        vk: 0x52,
    }));
    assert_eq!(super::active_shortcut_label().as_deref(), Some("Win+R"));

    super::set_active_shortcut(Some(ParsedShortcut {
        modifiers: MOD_ALT,
        vk: 0x20,
    }));
    assert_eq!(super::active_shortcut_label().as_deref(), Some("Alt+Space"));
    assert!(!super::uses_plain_win_prefix());

    super::set_active_shortcut(None);
    assert_eq!(super::active_shortcut_label(), None);
    assert!(!super::uses_plain_win_prefix());

    // Restore default chord for subsequent test isolation.
    super::set_active_shortcut(Some(ParsedShortcut {
        modifiers: MOD_WIN,
        vk: 0x52,
    }));
}
