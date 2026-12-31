//! These fixtures are never shown or activated. Native nonclient calculation,
//! styles, HWND lifetime and physical snapshots are real; no user input or
//! visible-user-window enumeration is used.
use super::*;
use anyremote_windows_control::WindowTracker;
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
    },
    core::w,
};

#[derive(Clone, Copy)]
enum Mode {
    System,
    ClientCaption,
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE receives our live Box<Mode>; the fixture retains it
    // until after DestroyWindow. Only our own window messages carry these pointers.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let mode = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mode;
        if message == WM_NCCALCSIZE && !mode.is_null() && matches!(*mode, Mode::ClientCaption) {
            // Keep the supplied outer rectangle as the complete client area,
            // despite retaining WS_CAPTION, as a custom title bar does.
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

struct Fixture {
    hwnd: HWND,
    _mode: Box<Mode>,
    _pixels: native::PhysicalPixels,
}
impl Fixture {
    fn new(style: WINDOW_STYLE, extended: WINDOW_EX_STYLE, mode: Mode) -> Self {
        let pixels = native::PhysicalPixels::new().unwrap();
        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            // SAFETY: static class and callback in this process, with no external code.
            unsafe {
                assert_ne!(
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(procedure),
                        hInstance: HINSTANCE(GetModuleHandleW(None).unwrap().0),
                        lpszClassName: w!("AnyRemote.Frame.PrivateFixture"),
                        ..Default::default()
                    }),
                    0
                );
            }
        });
        let mode = Box::new(mode);
        // SAFETY: no WS_VISIBLE or ShowWindow, activation or input. The local
        // state stays live until this exact own window is destroyed on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                extended | WS_EX_NOACTIVATE,
                w!("AnyRemote.Frame.PrivateFixture"),
                w!("Native frame fixture"),
                style,
                100,
                100,
                640,
                480,
                None,
                None,
                Some(HINSTANCE(GetModuleHandleW(None).unwrap().0)),
                Some((&*mode as *const Mode).cast()),
            )
            .unwrap()
        };
        // SAFETY: read-only verification of the newly created own fixture.
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());
        Self {
            hwnd,
            _mode: mode,
            _pixels: pixels,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: same-thread exact own window; state is dropped afterwards.
        unsafe { DestroyWindow(self.hwnd).unwrap() };
    }
}

fn snapshot(target: &TrackedWindow) -> WindowSnapshot {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match target.snapshot() {
            Ok(value) => return value,
            Err(anyremote_windows_control::Error::StateChanged) if Instant::now() < deadline => {
                std::thread::yield_now();
            }
            error => panic!("fixture snapshot: {error:?}"),
        }
    }
}
fn stable_read(target: &TrackedWindow) -> (WindowSnapshot, Option<WindowFrame>) {
    let expected = snapshot(target);
    // Ordinary initial/native snapshots are stable; Unknown is never silently
    // retried into a positive classification here.
    let frame = read(target, &expected);
    (expected, frame)
}
fn read(target: &TrackedWindow, expected: &WindowSnapshot) -> Option<WindowFrame> {
    super::read(target, expected, native::monitor_dpi(target).ok()?)
}
fn all(system_caption: bool) -> WindowFrame {
    WindowFrame {
        system_caption,
        can_minimize: true,
        can_maximize: true,
        can_resize: true,
    }
}

#[test]
fn native_normal_maximized_and_tool_frames_have_a_nonclient_caption() {
    for (style, extended) in [
        (WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0)),
        (WS_OVERLAPPEDWINDOW | WS_MAXIMIZE, WINDOW_EX_STYLE(0)),
        (WS_OVERLAPPEDWINDOW, WS_EX_TOOLWINDOW),
    ] {
        let fixture = Fixture::new(style, extended, Mode::System);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        let (snapshot, actual) = stable_read(&target);
        assert_eq!(snapshot.maximized, style.contains(WS_MAXIMIZE));
        assert_eq!(
            actual,
            Some(all(true)),
            "style={style:?}, snapshot={snapshot:?}"
        );
    }
}

#[test]
fn native_fixed_frame_and_captionless_frame_preserve_style_hints() {
    for (style, expected) in [
        (
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            WindowFrame {
                system_caption: true,
                can_minimize: true,
                can_maximize: false,
                can_resize: false,
            },
        ),
        (
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX,
            all(false),
        ),
    ] {
        let fixture = Fixture::new(style, WINDOW_EX_STYLE(0), Mode::System);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(fixture.hwnd).unwrap();
        assert_eq!(stable_read(&target).1, Some(expected));
    }
}

#[test]
fn native_custom_client_caption_does_not_duplicate_a_system_title_bar() {
    let fixture = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::ClientCaption);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let (snapshot, actual) = stable_read(&target);
    assert_eq!(snapshot.client, snapshot.window);
    assert_eq!(
        style(fixture.hwnd, GWL_STYLE).unwrap() & WS_CAPTION.0,
        WS_CAPTION.0
    );
    assert_eq!(actual, Some(all(false)));
}

#[test]
fn native_minimized_frame_and_ended_lifetime_are_unknown() {
    let fixture = Fixture::new(
        WS_OVERLAPPEDWINDOW | WS_MINIMIZE,
        WINDOW_EX_STYLE(0),
        Mode::System,
    );
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let expected = snapshot(&target);
    assert!(expected.minimized);
    assert_eq!(read(&target, &expected), None);
    drop(fixture);
    assert_eq!(read(&target, &expected), None);
}

#[test]
fn a_stale_directory_snapshot_or_stopped_observer_cannot_publish_frame_hints() {
    let fixture = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let expected = snapshot(&target);
    // SAFETY: resize only this test's hidden non-activating window. No foreign
    // HWND, z-order, activation, system display or input operation is involved.
    unsafe {
        SetWindowPos(
            fixture.hwnd,
            None,
            0,
            0,
            650,
            490,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .unwrap()
    };
    let current = snapshot(&target);
    assert_ne!(expected.window, current.window);
    assert_eq!(read(&target, &expected), None);
    // SetWindowPos returned, but its WinEvent can still invalidate a sample
    // between snapshot and read. Retry only an observed change, never a stable
    // Unknown classification. Unrelated tracker changes can likewise make an
    // individual native snapshot return StateChanged.
    let deadline = Instant::now() + Duration::from_secs(2);
    let current = loop {
        let before = snapshot(&target);
        let revision = tracker.revision();
        let actual = read(&target, &before);
        if actual.is_some() {
            assert_eq!(actual, Some(all(true)));
            break before;
        }
        let after = target.snapshot();
        let last_revision = tracker.revision();
        let changed = match &after {
            Ok(after) => !same_sample(&before, after) || revision != last_revision,
            Err(anyremote_windows_control::Error::StateChanged) => true,
            Err(error) => panic!("frame fixture observation failed: {error:?}"),
        };
        assert!(
            changed,
            "stable frame fixture returned Unknown: before={before:?}, after={after:?}, tracker={revision}/{last_revision}"
        );
        assert!(
            Instant::now() < deadline,
            "frame fixture kept changing: before={before:?}, after={after:?}, tracker={revision}/{last_revision}"
        );
        std::thread::yield_now();
    };
    assert_eq!(read(&target, &expected), None);
    drop(tracker);
    assert_eq!(read(&target, &current), None);
}

#[test]
fn partial_caption_menu_and_mixed_dpi_geometry_stay_unknown() {
    let fixture = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let expected = snapshot(&target);
    let attrs = attributes(&target, &expected, native::monitor_dpi(&target).unwrap()).unwrap();
    assert_eq!(classify(&expected, attrs), Some(all(true)));
    let mut partial = expected.clone();
    partial.client.top -= 1;
    assert_eq!(classify(&partial, attrs), None);
    let mut wrapped_menu = expected.clone();
    wrapped_menu.client.top += attrs.caption_height;
    assert_eq!(
        classify(&wrapped_menu, Attributes { menu: 1, ..attrs }),
        Some(all(true))
    );
    let mut eaten_menu = expected.clone();
    eaten_menu.client.top = eaten_menu.window.top;
    assert_eq!(classify(&eaten_menu, Attributes { menu: 1, ..attrs }), None);
    let mut mixed = expected.clone();
    mixed.dpi += 24;
    assert_eq!(classify(&mixed, attrs), None);
    assert_eq!(super::read(&target, &expected, expected.dpi + 24), None);
    assert!(!same_sample(&expected, &mixed));
    let mut interrupted = expected.clone();
    interrupted.input_revision += 1;
    assert!(!same_sample(&expected, &interrupted));
    let mut unrelated = expected.clone();
    unrelated.revision += 1;
    assert!(same_sample(&expected, &unrelated));
}

#[test]
fn bitmap_scaled_custom_caption_and_captionless_frames_classify_without_system_bar() {
    let custom = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::ClientCaption);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(custom.hwnd).unwrap();
    let expected = snapshot(&target);
    let attrs = attributes(&target, &expected, expected.dpi * 2).unwrap();
    // DPI-unaware custom-chrome window (e.g. 96 DPI on 192 DPI monitor) with
    // client.top == window.top must classify as custom chrome (`system_caption: false`).
    assert_eq!(classify(&expected, attrs), Some(all(false)));
    assert_eq!(
        classify(&expected, Attributes { menu: 1, ..attrs }),
        None,
        "menu-bearing window with zero top inset remains ambiguous"
    );

    let popup = Fixture::new(
        WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX,
        WINDOW_EX_STYLE(0),
        Mode::System,
    );
    let popup_target = tracker.track(popup.hwnd).unwrap();
    let popup_snap = snapshot(&popup_target);
    let popup_attrs = attributes(&popup_target, &popup_snap, popup_snap.dpi * 2).unwrap();
    assert_eq!(classify(&popup_snap, popup_attrs), Some(all(false)));
}

#[test]
fn maximized_and_mixed_dpi_custom_frames_classify_without_system_caption() {
    let fixture = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let base = snapshot(&target);

    // Case 1: Maximized custom-chrome window (e.g. Electron/VS Code) on a 96-DPI
    // monitor whose maximized border overhang stayed at 192 DPI (13px > 96-DPI
    // native_top - caption_height = 8px). `top == border` still proves no caption.
    let mut stale_overhang = base.clone();
    stale_overhang.dpi = 96;
    stale_overhang.maximized = true;
    stale_overhang.window = Rect {
        left: -13,
        top: -13,
        right: 3853,
        bottom: 1045,
    };
    stale_overhang.client = Rect {
        left: 0,
        top: 0,
        right: 3840,
        bottom: 1032,
    };
    let attrs_96 = Attributes {
        style: WS_OVERLAPPEDWINDOW.0,
        extended: 0,
        menu: 0,
        monitor_dpi: 96,
        caption_height: 23,
        native_top: 31,
    };
    assert_eq!(classify(&stale_overhang, attrs_96), Some(all(false)));

    // Case 2: Maximized custom-chrome window with slightly asymmetric side/bottom
    // frame overhangs (e.g. left=7, top=7, right=9, bottom=9).
    let mut asymmetric = stale_overhang.clone();
    asymmetric.window = Rect {
        left: -7,
        top: -7,
        right: 3849,
        bottom: 1041,
    };
    assert_eq!(classify(&asymmetric, attrs_96), Some(all(false)));

    // Case 3: Mixed-DPI (`!same_dpi`) maximized custom-chrome window (`top == border > 0`).
    let mut mixed_max_custom = stale_overhang.clone();
    mixed_max_custom.window = Rect {
        left: -16,
        top: -16,
        right: 3856,
        bottom: 1048,
    };
    let attrs_mixed = Attributes {
        monitor_dpi: 192,
        ..attrs_96
    };
    assert_eq!(classify(&mixed_max_custom, attrs_mixed), Some(all(false)));

    // Case 4: Mixed-DPI normal custom-chrome window with 1px/2px top border (`top <= border`).
    let mut mixed_normal_custom = base.clone();
    mixed_normal_custom.dpi = 96;
    mixed_normal_custom.maximized = false;
    mixed_normal_custom.window = Rect {
        left: 100,
        top: 100,
        right: 1100,
        bottom: 900,
    };
    mixed_normal_custom.client = Rect {
        left: 116,
        top: 102,
        right: 1084,
        bottom: 884,
    };
    assert_eq!(
        classify(&mixed_normal_custom, attrs_mixed),
        Some(all(false))
    );

    // Case 5: Mixed-DPI maximized standard system-caption window (`top = border + caption`)
    // must remain unknown (`None`), never misclassified as custom chrome.
    let mut mixed_max_system = mixed_max_custom.clone();
    mixed_max_system.client.top = 46; // top inset = 62 > border = 16
    assert_eq!(classify(&mixed_max_system, attrs_mixed), None);

    // Case 6: Odd mixed-DPI frame with zero bottom inset and nonzero top stays unknown.
    let mut odd_zero_bottom = mixed_max_custom.clone();
    odd_zero_bottom.window.bottom = odd_zero_bottom.client.bottom;
    assert_eq!(classify(&odd_zero_bottom, attrs_mixed), None);

    // Case 7: Menu-bearing window with `top == border` remains unknown.
    assert_eq!(
        classify(
            &stale_overhang,
            Attributes {
                menu: 1,
                ..attrs_96
            }
        ),
        None
    );
}

#[test]
fn native_frame_metadata_only_leaves_the_independent_root_directory() {
    let fixture = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(fixture.hwnd).unwrap();
    let mut member = crate::family::Member {
        snapshot: snapshot(&target),
        target,
        app_id: 1,
        app_name: None,
        app_group_id: None,
        parent: None,
        role: anyremote_session::WindowRole::Independent,
        no_activate: false,
        click_through: false,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        z_order: 0,
    };
    assert_eq!(member.info().unwrap().frame, Some(all(true)));
    let second = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let other = tracker.track(second.hwnd).unwrap();
    assert_ne!(member.target.id(), other.id());
    let started = member.info().unwrap().process_start_time.unwrap();
    assert_ne!(started, 0);
    assert_eq!(Some(started), other.process_start_time());
    member.role = anyremote_session::WindowRole::Owned;
    assert_eq!(member.info().unwrap().frame, None);
    member.role = anyremote_session::WindowRole::Menu;
    assert_eq!(member.info().unwrap().frame, None);
}

#[test]
fn activation_selection_skips_hidden_and_no_activate_popups() {
    let root_fx = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let popup_fx = Fixture::new(WS_POPUP, WS_EX_NOACTIVATE, Mode::System);
    let dialog_fx = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::System);
    let tracker = WindowTracker::new().unwrap();
    let root_target = tracker.track(root_fx.hwnd).unwrap();
    let popup_target = tracker.track(popup_fx.hwnd).unwrap();
    let dialog_target = tracker.track(dialog_fx.hwnd).unwrap();

    let mut root = crate::family::Member {
        snapshot: snapshot(&root_target),
        target: root_target,
        app_id: 1,
        app_name: None,
        app_group_id: None,
        parent: None,
        role: anyremote_session::WindowRole::Independent,
        no_activate: false,
        click_through: false,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        z_order: 2,
    };
    root.snapshot.visible = true;
    root.snapshot.enabled = true;
    root.snapshot.minimized = false;
    root.snapshot.foreground = false;

    let mut cached_popup = crate::family::Member {
        snapshot: snapshot(&popup_target),
        target: popup_target,
        app_id: 1,
        app_name: None,
        app_group_id: None,
        parent: Some(root.target.id().value()),
        role: anyremote_session::WindowRole::Owned,
        no_activate: true,
        click_through: false,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        z_order: 0,
    };
    cached_popup.snapshot.visible = true;
    cached_popup.snapshot.enabled = true;
    cached_popup.snapshot.minimized = false;
    cached_popup.snapshot.foreground = true;

    // Even when a WinUI PopupWindowSiteBridge is topmost or retains stale foreground,
    // WS_EX_NOACTIVATE prevents selecting it as the SetForegroundWindow target.
    let family = vec![cached_popup.clone(), root.clone()];
    assert_eq!(
        crate::family::select_activation_target(&family).map(|m| m.target.id()),
        Some(root.target.id())
    );

    // An owned popup without WS_EX_NOACTIVATE that hid into a popup cache is also skipped.
    cached_popup.no_activate = false;
    cached_popup.snapshot.visible = false;
    let family = vec![cached_popup.clone(), root.clone()];
    assert_eq!(
        crate::family::select_activation_target(&family).map(|m| m.target.id()),
        Some(root.target.id())
    );

    // A visible, enabled owned dialog in front of the root is selected.
    let mut dialog = crate::family::Member {
        snapshot: snapshot(&dialog_target),
        target: dialog_target,
        app_id: 1,
        app_name: None,
        app_group_id: None,
        parent: Some(root.target.id().value()),
        role: anyremote_session::WindowRole::Owned,
        no_activate: false,
        click_through: false,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        z_order: 1,
    };
    dialog.snapshot.visible = true;
    dialog.snapshot.enabled = true;
    dialog.snapshot.minimized = false;
    dialog.snapshot.foreground = false;
    let family = vec![cached_popup, dialog.clone(), root.clone()];
    assert_eq!(
        crate::family::select_activation_target(&family).map(|m| m.target.id()),
        Some(dialog.target.id())
    );

    // Minimized root remains selectable when no unminimized surface exists.
    root.snapshot.minimized = true;
    let family = vec![root.clone()];
    assert_eq!(
        crate::family::select_activation_target(&family).map(|m| m.target.id()),
        Some(root.target.id())
    );
}

fn settled_read(
    tracker: &WindowTracker,
    target: &TrackedWindow,
) -> (WindowSnapshot, Option<WindowFrame>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let before = snapshot(target);
        let revision = tracker.revision();
        let actual = read(target, &before);
        if actual.is_some() {
            return (before, actual);
        }
        let after = target.snapshot();
        let last_revision = tracker.revision();
        let changed = match &after {
            Ok(after) => !same_sample(&before, after) || revision != last_revision,
            Err(anyremote_windows_control::Error::StateChanged) => true,
            Err(error) => panic!("frame fixture observation failed: {error:?}"),
        };
        if !changed {
            return (before, None);
        }
        assert!(Instant::now() < deadline, "frame fixture kept changing");
        std::thread::yield_now();
    }
}

#[test]
fn root_content_rect_includes_classic_menu_bars_wrapped_menus_and_scrollbars_while_preserving_custom_chrome()
 {
    let tracker = WindowTracker::new().unwrap();

    // 1. Standard window with classic HMENU (Win10 Notepad / Regedit / HeidiSQL).
    let with_menu = Fixture::new(WS_OVERLAPPEDWINDOW, WS_EX_CLIENTEDGE, Mode::System);
    // SAFETY: local owned menu attached to our hidden fixture; DestroyWindow destroys it.
    let menu = unsafe {
        let menu = CreateMenu().unwrap();
        for label in [w!("File"), w!("Edit"), w!("Format"), w!("View"), w!("Help")] {
            AppendMenuW(menu, MF_STRING, 1, label).unwrap();
        }
        SetMenu(with_menu.hwnd, Some(menu)).unwrap();
        // Force synchronous WM_NCCALCSIZE recalculation after SetMenu.
        SetWindowPos(
            with_menu.hwnd,
            None,
            0,
            0,
            640,
            480,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .unwrap();
        menu
    };
    let _ = menu;
    let menu_target = tracker.track(with_menu.hwnd).unwrap();
    let (snap, frame) = settled_read(&tracker, &menu_target);
    let mut pure_frame = RECT::default();
    // SAFETY: read-only DPI-aware non-menu frame metric without WS_EX_CLIENTEDGE.
    unsafe {
        AdjustWindowRectExForDpi(
            &mut pure_frame,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            snap.dpi,
        )
        .unwrap();
    }
    let expected_top_inset = -pure_frame.top;

    let content = root_content_rect(&snap);
    assert!(
        content.top < snap.client.top,
        "menu bar band must be included above native client.top: content={content:?} client={:?}",
        snap.client
    );
    assert_eq!(
        content.top - snap.window.top,
        expected_top_inset,
        "WS_EX_CLIENTEDGE must not clip 2px off the menu bar top"
    );
    assert_eq!(frame, Some(all(true)));
    // client_outer_extent round-trips content size back to the exact outer window size.
    assert_eq!(
        native::client_outer_extent(&snap, [content.width(), content.height()]).unwrap(),
        [snap.window.width() as i32, snap.window.height() as i32]
    );
    // Outbound wire geometry carries content while raw IPC geometry keeps native client.
    let wire = crate::window_stream::geometry(&snap, [0, 0]);
    let raw = crate::window_stream::raw_geometry(&snap, [0, 0]);
    assert_eq!(
        wire.client,
        [content.left, content.top, content.right, content.bottom]
    );
    assert_eq!(
        raw.client,
        [
            snap.client.left,
            snap.client.top,
            snap.client.right,
            snap.client.bottom
        ]
    );

    // Narrow the window so the menu bar wraps to 2+ rows: native client.top
    // moves down, yet `window_frame::read` stays `system_caption: true` and
    // `content.top - window.top` stays constant (preventing viewport resize oscillation).
    // SAFETY: resizes only our hidden private fixture.
    unsafe {
        SetWindowPos(
            with_menu.hwnd,
            None,
            0,
            0,
            160,
            480,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        )
        .unwrap();
    }
    let (narrow_snap, narrow_frame) = settled_read(&tracker, &menu_target);
    assert!(
        narrow_snap.client.top - narrow_snap.window.top > snap.client.top - snap.window.top,
        "narrowing must wrap the classic menu bar onto multiple rows"
    );
    let narrow_content = root_content_rect(&narrow_snap);
    assert_eq!(
        narrow_content.top - narrow_snap.window.top,
        expected_top_inset,
        "wrapped menu bar must keep content top inset invariant"
    );
    assert_eq!(narrow_frame, Some(all(true)));

    // 2. Top-level WS_VSCROLL | WS_HSCROLL window (PuTTY / classic conhost).
    let with_scroll = Fixture::new(
        WS_OVERLAPPEDWINDOW | WS_VSCROLL | WS_HSCROLL,
        WINDOW_EX_STYLE(0),
        Mode::System,
    );
    let scroll_target = tracker.track(with_scroll.hwnd).unwrap();
    let scroll_snap = snapshot(&scroll_target);
    let scroll_content = root_content_rect(&scroll_snap);
    assert!(
        scroll_content.right > scroll_snap.client.right
            && scroll_content.bottom > scroll_snap.client.bottom,
        "nonclient top-level scrollbars must be included in content: content={scroll_content:?} client={:?}",
        scroll_snap.client
    );

    // 3. Custom WM_NCCALCSIZE title bar (Chrome / VS Code / Win11 Notepad)
    // must remain strictly equal to native client.
    let custom = Fixture::new(WS_OVERLAPPEDWINDOW, WINDOW_EX_STYLE(0), Mode::ClientCaption);
    let custom_target = tracker.track(custom.hwnd).unwrap();
    let custom_snap = snapshot(&custom_target);
    assert_eq!(root_content_rect(&custom_snap), custom_snap.client);

    // 4. Custom taller WM_NCCALCSIZE borders without HMENU/scrollbars, DPI
    // mismatch, and minimized windows all safely preserve native client.
    assert_eq!(
        compute_root_content_rect(
            snap.window,
            snap.client,
            WS_OVERLAPPEDWINDOW.0,
            0,
            false,
            snap.dpi,
            snap.dpi,
            false
        ),
        snap.client
    );
    assert_eq!(
        compute_root_content_rect(
            snap.window,
            snap.client,
            WS_OVERLAPPEDWINDOW.0,
            0,
            true,
            snap.dpi,
            snap.dpi + 48,
            false
        ),
        snap.client
    );
    assert_eq!(
        compute_root_content_rect(
            snap.window,
            snap.client,
            WS_OVERLAPPEDWINDOW.0,
            0,
            true,
            snap.dpi,
            snap.dpi,
            true
        ),
        snap.client
    );

    // 5. Owned surface visible DWM bounds trim ~7px invisible shadow borders
    // while keeping dialog title bars / close buttons clickable, and fall back
    // to client when unavailable.
    let owned_window = Rect {
        left: 100,
        top: 100,
        right: 420,
        bottom: 300,
    };
    let owned_client = Rect {
        left: 108,
        top: 131,
        right: 412,
        bottom: 292,
    };
    let dwm_visible = Rect {
        left: 107,
        top: 100,
        right: 413,
        bottom: 293,
    };
    assert_eq!(
        compute_owned_content_rect(owned_window, owned_client, Some(dwm_visible)),
        dwm_visible
    );
    assert_eq!(
        compute_owned_content_rect(owned_window, owned_client, None),
        owned_client
    );
}

#[test]
fn maximized_content_clips_untrimmed_custom_chrome_overhang_to_work_area() {
    let work = Rect {
        left: 0,
        top: 0,
        right: 2880,
        bottom: 1824,
    };

    // Standard maximized window already matches rcWork -> unchanged.
    assert_eq!(clip_maximized_content_to_work(work, work), work);

    // Classic-menu maximized window sits strictly inside rcWork -> unchanged.
    let classic_menu = Rect {
        left: 0,
        top: 46,
        right: 2880,
        bottom: 1824,
    };
    assert_eq!(
        clip_maximized_content_to_work(classic_menu, work),
        classic_menu
    );

    // Custom-chrome maximized window that forgets to inset its 13px WS_MAXIMIZE
    // border on all four sides -> clipped cleanly to rcWork.
    assert_eq!(
        clip_maximized_content_to_work(
            Rect {
                left: -13,
                top: -13,
                right: 2893,
                bottom: 1836,
            },
            work,
        ),
        work
    );

    // Custom-chrome maximized window anchored at (0, 0) with 26px bottom/right
    // border overhang extending into the taskbar band -> clipped cleanly to rcWork.
    assert_eq!(
        clip_maximized_content_to_work(
            Rect {
                left: 0,
                top: 0,
                right: 2906,
                bottom: 1849,
            },
            work,
        ),
        work
    );

    // Degenerate or disjoint work area safely preserves original content.
    let empty = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    assert_eq!(
        clip_maximized_content_to_work(classic_menu, empty),
        classic_menu
    );
    let disjoint = Rect {
        left: 3000,
        top: 0,
        right: 4920,
        bottom: 1040,
    };
    assert_eq!(
        clip_maximized_content_to_work(classic_menu, disjoint),
        classic_menu
    );
}

#[path = "win10_e2e_tests.rs"]
mod win10_e2e;
