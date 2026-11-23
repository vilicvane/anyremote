//! Native frame/extent decisions for self-owned, never-shown windows. This does
//! not emulate DPI messages or claim WGC acceptance: routing and the actual
//! first-frame barrier remain the production path after the resize decision.
use super::*;
use crate::runtime::cleanup::tests::native_test_desktop::{TestDesktop, isolated};
use windows::{Win32::Foundation::HWND, core::w};

struct Window(HWND);
impl Window {
    fn new(style: WINDOW_STYLE) -> Self {
        // SAFETY: a self-owned, hidden root on the private non-input desktop.
        // No ShowWindow, activation, display configuration or input is used.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("AnyRemote natural fixed viewport fixture"),
                style,
                100,
                100,
                1200,
                900,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        })
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: destroy only this fixture on its creating thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn snapshot(target: &TrackedWindow) -> WindowSnapshot {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match target.snapshot() {
            Ok(snapshot) => return snapshot,
            Err(anyremote_windows_control::Error::StateChanged) if Instant::now() < deadline => {
                std::thread::yield_now();
            }
            error => panic!("own fixture snapshot: {error:?}"),
        }
    }
}

#[test]
fn fixed_native_frame_keeps_its_current_extent_above_and_below_client_request() {
    if isolated(concat!(
        module_path!(),
        "::fixed_native_frame_keeps_its_current_extent_above_and_below_client_request"
    )) {
        return;
    }
    let _desktop = TestDesktop::new();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let window = Window::new(WS_CAPTION | WS_SYSMENU);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let before = snapshot(&target);
    let dpi = native::monitor_dpi(&target).unwrap();
    let fixed = crate::window_frame::read(&target, &before, dpi).unwrap();
    assert!(!fixed.can_resize);
    let original = [before.client.width(), before.client.height()];
    assert!(original[0] > 320 && original[1] > 200);
    for client in [[320, 200], [8192, 8192]] {
        let requested = physical_extent(client, dpi, dpi);
        for initial_fixed in [false, true] {
            assert_eq!(
                viewport_resize_size(&before, Some(fixed), requested, initial_fixed),
                None
            );
        }
        let actual = snapshot(&target);
        assert_eq!(actual.window, before.window);
        assert_eq!(actual.client, before.client);
    }
    // A fixed-size APP can still change its own natural layout. Its latest
    // observed extent must be preserved, not cached from the initial request.
    // Grow-to constants can both hit a small runner's native tracking maximum.
    // Shrink from the actual outer extent so this source-side change is reachable.
    let next = [before.window.width() - 64, before.window.height() - 48];
    // SAFETY: a synchronous placement of our own hidden window, no activation.
    unsafe {
        SetWindowPos(
            window.0,
            None,
            0,
            0,
            i32::try_from(next[0]).unwrap(),
            i32::try_from(next[1]).unwrap(),
            SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .unwrap();
    }
    let changed = snapshot(&target);
    assert_eq!([changed.window.width(), changed.window.height()], next);
    assert_ne!(changed.client, before.client);
    assert_eq!(
        viewport_resize_size(
            &changed,
            crate::window_frame::read(&target, &changed, dpi),
            original,
            true
        ),
        None
    );
    assert_eq!(snapshot(&target).client, changed.client);
}

#[test]
fn resizable_native_frame_keeps_requested_extent_and_maximized_source_keeps_work_area() {
    if isolated(concat!(
        module_path!(),
        "::resizable_native_frame_keeps_requested_extent_and_maximized_source_keeps_work_area"
    )) {
        return;
    }
    let _desktop = TestDesktop::new();
    let _pixels = native::PhysicalPixels::new().unwrap();
    let window = Window::new(WS_OVERLAPPEDWINDOW);
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let before = snapshot(&target);
    let dpi = native::monitor_dpi(&target).unwrap();
    let resizable = crate::window_frame::read(&target, &before, dpi).unwrap();
    assert!(resizable.can_resize);
    for initial_fixed in [false, true] {
        assert_eq!(
            viewport_resize_size(&before, Some(resizable), [320, 200], initial_fixed),
            Some([320, 200])
        );
    }
    assert_eq!(
        viewport_resize_size(
            &before,
            Some(resizable),
            [before.client.width(), before.client.height()],
            false,
        ),
        Some([before.client.width(), before.client.height()])
    );
    // A missing frame hint does not turn the root into a fixed-size window.
    let unknown = crate::window_frame::read(&target, &before, dpi + 1);
    assert_eq!(unknown, None);
    assert_eq!(
        viewport_resize_size(&before, unknown, [320, 200], false),
        Some([320, 200])
    );
    // Model an unclassifiable frame during DPI routing: an initially proven
    // fixed root keeps its natural extent, while unknown/resizable stays legacy.
    assert_eq!(
        viewport_resize_size(&before, unknown, [320, 200], true),
        None
    );
    // The maximized condition is a scalar branch; no show-state write occurs.
    let mut maximized = before.clone();
    maximized.maximized = true;
    assert_eq!(
        viewport_resize_size(&maximized, Some(resizable), [320, 200], false),
        None
    );
    assert_eq!(snapshot(&target).window, before.window);
}
