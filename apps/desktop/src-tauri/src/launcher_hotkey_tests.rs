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

#[test]
fn desktop_grab_forwards_alt_tab_win_space_and_win_chords_and_keeps_virtual_desktop_local() {
    use super::{DesktopGrab, DesktopGrabAction, PostedKey};
    use crate::settings::{MOD_ALT, MOD_CTRL, MOD_SHIFT};
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::{VK_D, VK_LEFT, VK_LWIN, VK_R, VK_SNAPSHOT, VK_SPACE, VK_TAB},
        WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP},
    };

    let mut grab = DesktopGrab::default();
    let surface = 0x1234_isize;
    let key = |msg, vk, scan, flags| PostedKey {
        msg,
        vk,
        scan,
        flags,
        repeat: false,
    };

    // 1. Alt+Tab (including auto-repeat) and Ctrl+Alt+Tab forward to remote desktop.
    assert!(matches!(
        grab.handle(surface, key(WM_SYSKEYDOWN, u32::from(VK_TAB.0), 0x0f, 0x20), true, MOD_ALT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_TAB.0) && !keys[0].repeat
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_SYSKEYDOWN, u32::from(VK_TAB.0), 0x0f, 0x20), true, MOD_ALT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_TAB.0) && keys[0].repeat
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_SYSKEYUP, u32::from(VK_TAB.0), 0x0f, 0x20), false, MOD_ALT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_TAB.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_TAB.0), 0x0f, 0x20), true, MOD_CTRL | MOD_ALT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_TAB.0) && !keys[0].repeat
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_TAB.0), 0x0f, 0x20), false, MOD_CTRL | MOD_ALT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_TAB.0)
    ));

    // 2. Bare Win tap defers DOWN and emits DOWN+UP on release (remote Start Menu).
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1),
            true,
            0,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_LWIN.0), 0x5b, 1), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 2 && keys[0].msg == WM_KEYDOWN && keys[1].msg == WM_KEYUP
    ));

    // 3. Win+R flushes Win DOWN and forwards the chord to remote desktop.
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1),
            true,
            0,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_R.0), 0x13, 0), true, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 2 && keys[0].vk == u32::from(VK_LWIN.0) && keys[1].vk == u32::from(VK_R.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_R.0), 0x13, 0), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_R.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_LWIN.0), 0x5b, 1), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_LWIN.0)
    ));

    // 4. Win+Space (including holding Win through auto-repeat and repeated
    //    Space taps) forwards cleanly to remote desktop IME switcher.
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1),
            true,
            0,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_SPACE.0), 0x39, 0), true, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 2 && keys[0].vk == u32::from(VK_LWIN.0) && !keys[0].repeat && keys[1].vk == u32::from(VK_SPACE.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_SPACE.0), 0x39, 0), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_SPACE.0)
    ));
    // Auto-repeat of held LWin while browsing the remote IME picker sets repeat=true.
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1), true, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_LWIN.0) && keys[0].repeat
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_SPACE.0), 0x39, 0), true, MOD_SHIFT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_SPACE.0) && !keys[0].repeat
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_SPACE.0), 0x39, 0), false, MOD_SHIFT, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_SPACE.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_LWIN.0), 0x5b, 1), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_LWIN.0)
    ));

    // 5. Win+Ctrl+Left switches local virtual desktop without leaking keys.
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1),
            true,
            MOD_CTRL,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LEFT.0), 0x4b, 1),
            true,
            MOD_CTRL,
            false
        ),
        DesktopGrabAction::SwitchVirtualDesktop { delta: -1 }
    );
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYUP, u32::from(VK_LEFT.0), 0x4b, 1),
            false,
            MOD_CTRL,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYUP, u32::from(VK_LWIN.0), 0x5b, 1),
            false,
            MOD_CTRL,
            false
        ),
        DesktopGrabAction::ConsumeOnly
    );

    // 6. PrintScreen / Alt+PrintScreen forward to remote desktop instead of
    //    opening local Windows 11 Snipping Tool.
    assert!(matches!(
        grab.handle(surface, key(WM_KEYDOWN, u32::from(VK_SNAPSHOT.0), 0x37, 1), true, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_SNAPSHOT.0)
    ));
    assert!(matches!(
        grab.handle(surface, key(WM_KEYUP, u32::from(VK_SNAPSHOT.0), 0x37, 1), false, 0, false),
        DesktopGrabAction::ForwardToRemote(ref keys) if keys.len() == 1 && keys[0].vk == u32::from(VK_SNAPSHOT.0)
    ));

    // 7. OS-owned Win held before entering the desktop viewer (e.g. after
    //    Win+Ctrl+Right switching into this desktop) passes repeats and UP
    //    through so local VK_LWIN never gets stuck down.
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_LWIN.0), 0x5b, 1),
            true,
            MOD_CTRL,
            true
        ),
        DesktopGrabAction::Pass
    );
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYUP, u32::from(VK_LWIN.0), 0x5b, 1),
            false,
            0,
            false
        ),
        DesktopGrabAction::Pass
    );

    // 8. Ordinary keys pass through unchanged.
    assert_eq!(
        grab.handle(
            surface,
            key(WM_KEYDOWN, u32::from(VK_D.0), 0x20, 0),
            true,
            0,
            false
        ),
        DesktopGrabAction::Pass
    );
}
