//! Read-only native frame hints for an already authorized independent root.
//! These describe stable style/geometry, not permission or a promise that the
//! application will accept a minimize, maximize or resize command.
use crate::native;
use anyremote_session::WindowFrame;
use anyremote_windows_control::{Rect, TrackedWindow, WindowSnapshot};
use windows::Win32::{
    Foundation::{GetLastError, HWND, RECT, SetLastError, WIN32_ERROR},
    Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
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
    let left = i64::from(client.left) - i64::from(window.left);
    let top = i64::from(client.top) - i64::from(window.top);
    let right = i64::from(window.right) - i64::from(client.right);
    let bottom = i64::from(window.bottom) - i64::from(client.bottom);
    let border = left.min(right).min(bottom);
    let system_caption = if attributes.style & WS_CAPTION.0 != WS_CAPTION.0 {
        false
    } else if attributes.menu == 0 && top <= border {
        // A real system caption always adds SM_CYCAPTION/SM_CYSMCAPTION on top
        // of the frame border (`top > border`) at every DPI. `top <= border`
        // (subsuming `top == 0`, 1px custom borders, and maximized custom-chrome
        // overhangs even when stale after a DPI/resolution switch or under mixed
        // DPI) proves a custom WM_NCCALCSIZE title bar.
        false
    } else if !same_dpi {
        // Remaining nonzero nonclient top insets under mismatched window/monitor
        // DPI stay unknown rather than mixing 96-DPI metrics with physical pixels.
        return None;
    } else if top == i64::from(attributes.native_top)
        || (attributes.menu != 0 && top > i64::from(attributes.native_top))
    {
        true
    } else if attributes.menu == 0
        && attributes.native_top >= attributes.caption_height
        && top <= i64::from(attributes.native_top - attributes.caption_height)
    {
        // WS_CAPTION alone is not evidence of a system title bar: a custom
        // WM_NCCALCSIZE can extend the client into all of its title-bar area.
        false
    } else {
        // Partial/custom nonclient areas without a classic menu remain ambiguous.
        return None;
    };
    Some(WindowFrame {
        system_caption,
        can_minimize: attributes.style & WS_MINIMIZEBOX.0 != 0,
        can_maximize: attributes.style & WS_MAXIMIZEBOX.0 != 0,
        can_resize: attributes.style & WS_THICKFRAME.0 != 0,
    })
}

/// Pure calculation of the presented/interactive content rectangle for a root
/// window (`⊇ client`). For standard system-caption windows at matching DPI
/// that carry Win32 `DefWindowProc` non-client controls (`HMENU` menu bar,
/// top-level `WS_VSCROLL`, or `WS_HSCROLL`), expands the corresponding edge(s)
/// up to the pure non-menu system frame (`AdjustWindowRectExForDpi(style,
/// FALSE, ex & !WS_EX_CLIENTEDGE, dpi)`). Windows without those OS non-client
/// controls (including custom `WM_NCCALCSIZE` frames with thinner or thicker
/// borders) stay strictly equal to `client`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_root_content_rect(
    window: Rect,
    client: Rect,
    style: u32,
    ex_style: u32,
    has_menu: bool,
    dpi: u32,
    monitor_dpi: u32,
    minimized: bool,
) -> Rect {
    let has_vscroll = style & WS_VSCROLL.0 != 0;
    let has_hscroll = style & WS_HSCROLL.0 != 0;
    if minimized
        || dpi == 0
        || dpi != monitor_dpi
        || (!has_menu && !has_vscroll && !has_hscroll)
        || style & WS_CHILD.0 != 0
        || style & WS_CAPTION.0 != WS_CAPTION.0
        || window.width() == 0
        || window.height() == 0
        || client.width() == 0
        || client.height() == 0
        || client.left < window.left
        || client.top < window.top
        || client.right > window.right
        || client.bottom > window.bottom
    {
        return client;
    }
    let mut frame = RECT::default();
    // SAFETY: local output RECT; strips WS_EX_CLIENTEDGE so sunken client
    // borders stay inside content and never clip 2px off a classic menu bar,
    // and strips WS_MAXIMIZE so maximized frame overhang matches normal chrome.
    let ok = unsafe {
        AdjustWindowRectExForDpi(
            &mut frame,
            WINDOW_STYLE(style & !WS_MAXIMIZE.0),
            false,
            WINDOW_EX_STYLE(ex_style & !WS_EX_CLIENTEDGE.0),
            dpi,
        )
        .is_ok()
    };
    if !ok {
        return client;
    }
    let left_inset = (-i64::from(frame.left)).max(0);
    let top_inset = (-i64::from(frame.top)).max(0);
    let right_inset = i64::from(frame.right).max(0);
    let bottom_inset = i64::from(frame.bottom).max(0);
    // Custom WM_NCCALCSIZE chrome (e.g. Chrome/VS Code/Electron/Win11 Notepad)
    // extends client.top into the system title bar (`top < top_inset`); leave
    // those windows strictly on their native client rectangle.
    if i64::from(client.top) - i64::from(window.top) < top_inset {
        return client;
    }
    let left_scrollbar = ex_style & WS_EX_LEFTSCROLLBAR.0 != 0;
    let mut left = client.left;
    let mut top = client.top;
    let mut right = client.right;
    let mut bottom = client.bottom;
    if has_menu {
        let def_top = (i64::from(window.top) + top_inset)
            .clamp(i64::from(window.top), i64::from(window.bottom)) as i32;
        top = top.min(def_top).max(window.top);
    }
    if has_vscroll {
        if left_scrollbar {
            let def_left = (i64::from(window.left) + left_inset)
                .clamp(i64::from(window.left), i64::from(window.right))
                as i32;
            left = left.min(def_left).max(window.left);
        } else {
            let def_right = (i64::from(window.right) - right_inset)
                .clamp(i64::from(window.left), i64::from(window.right))
                as i32;
            right = right.max(def_right).min(window.right);
        }
    }
    if has_hscroll {
        let def_bottom = (i64::from(window.bottom) - bottom_inset)
            .clamp(i64::from(window.top), i64::from(window.bottom)) as i32;
        bottom = bottom.max(def_bottom).min(window.bottom);
    }
    if right <= left || bottom <= top {
        return client;
    }
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

/// Intersect a maximized, non-fullscreen root window's content rectangle with
/// its monitor work area (`rcWork`). Standard windows inset their invisible
/// maximized resize border inside `WM_NCCALCSIZE` so `client` already equals
/// `rcWork`; custom-chrome frameworks that omit that inset leave `client`
/// overflowing `rcWork` on the sides and behind the taskbar, which Windows DWM
/// itself clips to `rcWork`.
pub(crate) fn clip_maximized_content_to_work(content: Rect, work: Rect) -> Rect {
    if work.width() == 0 || work.height() == 0 {
        return content;
    }
    let clipped = Rect {
        left: content.left.max(work.left),
        top: content.top.max(work.top),
        right: content.right.min(work.right),
        bottom: content.bottom.min(work.bottom),
    };
    if clipped.right > clipped.left && clipped.bottom > clipped.top {
        clipped
    } else {
        content
    }
}

/// Read live native attributes for `snapshot` and return its presented/interactive
/// root content rectangle, falling back cleanly to `snapshot.client` if the
/// window has no OS non-client menu/scrollbars or is synthetic/minimized/DPI-mismatched.
pub(crate) fn root_content_rect(snapshot: &WindowSnapshot) -> Rect {
    if snapshot.minimized || snapshot.dpi == 0 {
        return snapshot.client;
    }
    let Some(style) = style(snapshot.hwnd, GWL_STYLE) else {
        return snapshot.client;
    };
    // SAFETY: GetMenu is read-only and never creates or mutates a menu.
    let has_menu = !unsafe { GetMenu(snapshot.hwnd) }.0.is_null();
    let content = if !has_menu && style & (WS_VSCROLL.0 | WS_HSCROLL.0) == 0 {
        snapshot.client
    } else if let (Some(ex_style), Ok(monitor_dpi)) = (
        self::style(snapshot.hwnd, GWL_EXSTYLE),
        native::monitor_dpi_for_hwnd(snapshot.hwnd),
    ) {
        compute_root_content_rect(
            snapshot.window,
            snapshot.client,
            style,
            ex_style,
            has_menu,
            snapshot.dpi,
            monitor_dpi,
            snapshot.minimized,
        )
    } else {
        snapshot.client
    };

    if snapshot.maximized
        && let Ok(_pixels) = native::PhysicalPixels::new()
    {
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: read-only monitor bounds query in physical pixels for a live HWND.
        let ok = unsafe {
            let monitor = MonitorFromWindow(snapshot.hwnd, MONITOR_DEFAULTTONEAREST);
            !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool()
        };
        if ok
            && !native::classify_monitor_fullscreen(
                snapshot.window,
                snapshot.client,
                true,
                style,
                info.rcMonitor,
                info.rcWork,
            )
        {
            return clip_maximized_content_to_work(content, Rect::from(info.rcWork));
        }
    }

    content
}

/// Pure calculation of the interactive content rectangle for an owned non-root
/// surface (dialogs, popups, `#32768` menus): visible DWM extended frame
/// intersected with `window` (excluding invisible ~7px resize shadow borders)
/// and unioned with `client`.
pub(crate) fn compute_owned_content_rect(
    window: Rect,
    client: Rect,
    extended: Option<Rect>,
) -> Rect {
    if window.width() == 0
        || window.height() == 0
        || client.width() == 0
        || client.height() == 0
        || client.left < window.left
        || client.top < window.top
        || client.right > window.right
        || client.bottom > window.bottom
    {
        return client;
    }
    let Some(ext) = extended else {
        return client;
    };
    let visible = Rect {
        left: ext.left.max(window.left),
        top: ext.top.max(window.top),
        right: ext.right.min(window.right),
        bottom: ext.bottom.min(window.bottom),
    };
    if visible.width() == 0 || visible.height() == 0 {
        return client;
    }
    Rect {
        left: visible.left.min(client.left).max(window.left),
        top: visible.top.min(client.top).max(window.top),
        right: visible.right.max(client.right).min(window.right),
        bottom: visible.bottom.max(client.bottom).min(window.bottom),
    }
}

/// Read the DWM visible frame for an owned surface and return its interactive
/// content rectangle, falling back cleanly to `snapshot.client`.
pub(crate) fn owned_content_rect(snapshot: &WindowSnapshot) -> Rect {
    if snapshot.minimized || snapshot.window.width() == 0 || snapshot.window.height() == 0 {
        return snapshot.client;
    }
    let Ok(_pixels) = native::PhysicalPixels::new() else {
        return snapshot.client;
    };
    let mut bounds = RECT::default();
    // SAFETY: local output RECT; read-only DWM visible frame query in physical pixels.
    let extended = unsafe {
        if !IsWindow(Some(snapshot.hwnd)).as_bool() {
            return snapshot.client;
        }
        DwmGetWindowAttribute(
            snapshot.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut bounds).cast(),
            size_of::<RECT>() as u32,
        )
        .ok()
        .map(|()| Rect::from(bounds))
    };
    compute_owned_content_rect(snapshot.window, snapshot.client, extended)
}

#[cfg(test)]
#[path = "window_frame_tests.rs"]
mod tests;
