use super::{Decision, KeyState};

#[test]
fn shortcut_consumes_one_press_and_its_release_without_repeating() {
    let mut state = KeyState::new(false);
    assert_eq!(state.handle(true, true), Decision::Activate);
    assert_eq!(state.handle(true, true), Decision::Suppress);
    // Releasing Win before R must not leak a repeating R into the launcher.
    assert_eq!(state.handle(true, false), Decision::Suppress);
    assert_eq!(state.handle(false, false), Decision::Suppress);
    assert_eq!(state.handle(true, false), Decision::Pass);
    assert_eq!(state.handle(false, false), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Activate);
}

#[test]
fn ordinary_r_and_modified_chords_are_not_captured_mid_press() {
    let mut state = KeyState::new(false);
    assert_eq!(state.handle(true, false), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Pass);
    assert_eq!(state.handle(false, true), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Activate);
}

#[test]
fn starting_while_r_is_already_held_waits_for_the_next_press() {
    let mut state = KeyState::new(true);
    assert_eq!(state.handle(true, true), Decision::Pass);
    assert_eq!(state.handle(false, true), Decision::Pass);
    assert_eq!(state.handle(true, true), Decision::Activate);
}
