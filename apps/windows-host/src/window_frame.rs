//! Read-only native frame hints for an already authorized independent root.
//! These describe stable style/geometry, not permission or a promise that the
//! application will accept a minimize, maximize or resize command.
use crate::native;
use anyremote_session::WindowFrame;
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use windows::Win32::{
    Foundation::{GetLastError, HWND, RECT, SetLastError, WIN32_ERROR},
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attributes {
    style: u32,
    extended: u32,
    menu: usize,
    monitor_dpi: u32,
    caption_height: i32,
    native_top: i32,
}

/// None is unknown. Never replace it with a guessed system caption, especially
/// while a window is minimized, transitioning DPI, or changing its nonclient area.
pub(crate) fn read(
    target: &TrackedWindow,
    expected: &WindowSnapshot,
    monitor_dpi: u32,
) -> Option<WindowFrame> {
    let _pixels = native::PhysicalPixels::new().ok()?;
    let before = target.snapshot().ok()?;
    if !same_sample(expected, &before) {
        return None;
    }
    let first = attributes(target, &before, monitor_dpi)?;
    let result = classify(&before, first)?;
    // Reuse the directory's first monitor-DPI sample. One final read both
    // detects a transition and keeps this hint consistent with that wire field.
    let last = attributes(target, &before, native::monitor_dpi(target).ok()?)?;
    let after = target.snapshot().ok()?;
    (first == last && same_sample(&before, &after)).then_some(result)
}

fn same_sample(first: &WindowSnapshot, last: &WindowSnapshot) -> bool {
    // Global tracker revision can change because of unrelated windows. Every
    // fact used here, including the root-specific invalidation sequence, must agree.
    first.id == last.id
        && first.hwnd == last.hwnd
        && first.pid == last.pid
        && first.thread_id == last.thread_id
        && first.owner == last.owner
        && first.window == last.window
        && first.client == last.client
        && first.dpi == last.dpi
        && first.minimized == last.minimized
        && first.maximized == last.maximized
        && first.visible == last.visible
        && first.enabled == last.enabled
        && first.input_revision == last.input_revision
        && first.position_revision == last.position_revision
        && first.layout_revision == last.layout_revision
}

fn style(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> Option<u32> {
    // SAFETY: read-only native metadata. A zero style is valid; LastError
    // distinguishes it from failure. The retained target brackets these reads.
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let value = GetWindowLongPtrW(hwnd, index);
        (value != 0 || GetLastError().0 == 0).then_some(value as u32)
    }
}

fn attributes(
    target: &TrackedWindow,
    snapshot: &WindowSnapshot,
    monitor_dpi: u32,
) -> Option<Attributes> {
    if snapshot.dpi == 0 || snapshot.minimized {
        return None;
    }
    let hwnd = target.hwnd();
    let style = style(hwnd, GWL_STYLE)?;
    let extended = self::style(hwnd, GWL_EXSTYLE)?;
    if style & WS_CHILD.0 != 0 {
        return None;
    }
    // SAFETY: GetMenu is read-only and never creates or changes a system menu.
    let menu = unsafe { GetMenu(hwnd) }.0 as usize;
    let mut rectangle = RECT::default();
    // SAFETY: local output rectangle; no message or cross-process pointer. The
    // target's own styles and measured DPI select the system nonclient metrics.
    unsafe {
        AdjustWindowRectExForDpi(
            &mut rectangle,
            WINDOW_STYLE(style),
            menu != 0,
            WINDOW_EX_STYLE(extended),
            snapshot.dpi,
        )
        .ok()?;
    }
    let metric = if extended & WS_EX_TOOLWINDOW.0 != 0 {
        SM_CYSMCAPTION
    } else {
        SM_CYCAPTION
    };
    // SAFETY: read-only DPI-specific system metric, not a query into the APP.
    let caption_height = unsafe { GetSystemMetricsForDpi(metric, snapshot.dpi) };
    if caption_height <= 0 {
        return None;
    }
    Some(Attributes {
        style,
        extended,
        menu,
        monitor_dpi,
        caption_height,
        native_top: rectangle.top.checked_neg()?,
    })
}

fn classify(snapshot: &WindowSnapshot, attributes: Attributes) -> Option<WindowFrame> {
    let window = snapshot.window;
    let client = snapshot.client;
    if snapshot.minimized
        || snapshot.dpi == 0
        || attributes.monitor_dpi == 0
        || attributes.style & WS_CHILD.0 != 0
        || window.width() == 0
        || window.height() == 0
        || client.width() == 0
        || client.height() == 0
        || client.left < window.left
        || client.top < window.top
        || client.right > window.right
        || client.bottom > window.bottom
    {
        return None;
    }
    let same_dpi = snapshot.dpi == attributes.monitor_dpi;
    let top = i64::from(client.top) - i64::from(window.top);
    let system_caption = if attributes.style & WS_CAPTION.0 != WS_CAPTION.0 {
        false
    } else if attributes.menu == 0 && top == 0 {
        // Zero nonclient top inset (client.top == window.top with no menu)
        // proves a custom WM_NCCALCSIZE title bar at any DPI, including
        // DPI-unaware / system-aware bitmap-scaled apps on high-DPI monitors.
        false
    } else if !same_dpi {
        // Nonzero nonclient top inset under mismatched window/monitor DPI
        // stays unknown rather than mixing 96-DPI metrics with physical pixels.
        return None;
    } else if top == i64::from(attributes.native_top) {
        true
    } else if attributes.menu == 0
        && attributes.native_top >= attributes.caption_height
        && top <= i64::from(attributes.native_top - attributes.caption_height)
    {
        // WS_CAPTION alone is not evidence of a system title bar: a custom
        // WM_NCCALCSIZE can extend the client into all of its title-bar area.
        false
    } else {
        // Partial/custom nonclient areas and wrapped menus are ambiguous.
        return None;
    };
    Some(WindowFrame {
        system_caption,
        can_minimize: attributes.style & WS_MINIMIZEBOX.0 != 0,
        can_maximize: attributes.style & WS_MAXIMIZEBOX.0 != 0,
        can_resize: attributes.style & WS_THICKFRAME.0 != 0,
    })
}

#[cfg(test)]
#[path = "window_frame_tests.rs"]
mod tests;
