//! Short-lived `WH_MOUSE_LL` outside-click monitor for visible transient popups
//! (such as remote notification-area context menus).
//!
//! Native context menus dismiss on any pointer press outside the menu bounds
//! even when foreground transfer from Explorer's taskbar or overflow flyout did
//! not grant `WM_SETFOCUS` to the popup HWND. This hook stays installed only
//! while a transient popup is visible on the viewer's GUI thread and passes
//! every mouse event through unmodified.
use super::DISMISS_TRANSIENT_POPUP;
use std::cell::Cell;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{CreateRectRgn, DeleteObject, GetWindowRgn, PtInRegion, RGN_ERROR},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CallNextHookEx, GetWindowRect, HC_ACTION, HHOOK, IsWindow, IsWindowVisible,
        MSLLHOOKSTRUCT, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL,
        WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_XBUTTONDOWN,
    },
};

thread_local! {
    static HOOK: Cell<HHOOK> = const { Cell::new(HHOOK(std::ptr::null_mut())) };
    static TARGET_ROOT: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static TARGET_POPUP: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

pub(super) fn arm(root: HWND, owned_popup: HWND) {
    if root.0.is_null() {
        return;
    }

    TARGET_ROOT.set(root);
    TARGET_POPUP.set(owned_popup);

    if !HOOK.get().0.is_null() {
        return;
    }

    // SAFETY: installed on the viewer's active GUI message-pump thread; the
    // callback uses only lock-free thread-local Cells and `GetModuleHandleW`
    // borrows the current executable module for the process lifetime.
    unsafe {
        let module = GetModuleHandleW(None).ok();
        if let Ok(hook) =
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module.map(Into::into), 0)
        {
            HOOK.set(hook);
        }
    }
}

pub(super) fn sync_owned_popup(root: HWND, owned_popup: HWND) {
    if TARGET_ROOT.get() == root {
        TARGET_POPUP.set(owned_popup);
    }
}

pub(super) fn disarm(root: HWND) {
    if TARGET_ROOT.get() != root {
        return;
    }

    TARGET_ROOT.set(HWND::default());
    TARGET_POPUP.set(HWND::default());

    let hook = HOOK.replace(HHOOK::default());
    if !hook.0.is_null() {
        // SAFETY: uniquely unhooks the `WH_MOUSE_LL` handle installed on this thread.
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

fn is_dismiss_mouse_message(message: u32) -> bool {
    matches!(
        message,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    )
}

fn point_in_rect(pt: POINT, rect: RECT) -> bool {
    pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom
}

unsafe fn point_in_window_rect(hwnd: HWND, pt: POINT) -> bool {
    let mut rect = RECT::default();
    // SAFETY: caller validated `hwnd` is a live window handle.
    unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() && point_in_rect(pt, rect)
}

unsafe fn point_in_popup_window(hwnd: HWND, pt: POINT) -> bool {
    let mut rect = RECT::default();
    // SAFETY: caller validated `hwnd` is a live window handle.
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() || !point_in_rect(pt, rect) {
        return false;
    }

    // SAFETY: temporary GDI region created and freed within this scope.
    let rgn = unsafe { CreateRectRgn(0, 0, 0, 0) };
    if rgn.is_invalid() {
        return true;
    }

    // SAFETY: queries any non-rectangular clipping region applied to `hwnd`.
    let kind = unsafe { GetWindowRgn(hwnd, rgn) };
    let inside = if kind == RGN_ERROR {
        true
    } else {
        // SAFETY: `rgn` holds valid window-relative coordinates from `GetWindowRgn`.
        unsafe { PtInRegion(rgn, pt.x - rect.left, pt.y - rect.top) }.as_bool()
    };

    // SAFETY: frees the temporary GDI region allocated above.
    unsafe {
        let _ = DeleteObject(rgn.into());
    }

    inside
}

fn should_dismiss_for_click(root: HWND, popup: HWND, pt: POINT) -> bool {
    // SAFETY: read-only window visibility, rect, and region checks on HWNDs
    // owned by this GUI thread.
    unsafe {
        if !IsWindow(Some(root)).as_bool() || !IsWindowVisible(root).as_bool() {
            return false;
        }

        if point_in_window_rect(root, pt) {
            return false;
        }

        if !popup.0.is_null()
            && IsWindow(Some(popup)).as_bool()
            && IsWindowVisible(popup).as_bool()
            && point_in_popup_window(popup, pt)
        {
            return false;
        }

        true
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && is_dismiss_mouse_message(wparam.0 as u32) && lparam.0 != 0 {
        // SAFETY: User32 guarantees `lparam` points to a valid `MSLLHOOKSTRUCT`
        // for the duration of an `HC_ACTION` `WH_MOUSE_LL` callback.
        let pt = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
        let root = TARGET_ROOT.get();

        if !root.0.is_null() && should_dismiss_for_click(root, TARGET_POPUP.get(), pt) {
            // SAFETY: asynchronous no-payload post to our own GUI thread HWND.
            unsafe {
                let _ = PostMessageW(Some(root), DISMISS_TRANSIENT_POPUP, WPARAM(0), LPARAM(0));
            }
        }
    }

    // SAFETY: never swallow the click; pass unmodified to the next hook and target window.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::{
            Graphics::Gdi::{CombineRgn, RGN_OR, SetWindowRgn},
            UI::{
                HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
                WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, SW_HIDE, SW_SHOWNA, ShowWindow,
                    WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                    WS_POPUP,
                },
            },
        },
        core::w,
    };

    struct OwnedWindow(HWND);
    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: destroys only the test window owned by this thread.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    #[test]
    fn dismiss_message_filter_matches_only_mouse_button_downs() {
        assert!(is_dismiss_mouse_message(WM_LBUTTONDOWN));
        assert!(is_dismiss_mouse_message(WM_RBUTTONDOWN));
        assert!(is_dismiss_mouse_message(WM_MBUTTONDOWN));
        assert!(is_dismiss_mouse_message(WM_XBUTTONDOWN));

        assert!(!is_dismiss_mouse_message(WM_MOUSEMOVE));
        assert!(!is_dismiss_mouse_message(WM_LBUTTONUP));
        assert!(!is_dismiss_mouse_message(WM_MOUSEWHEEL));
    }

    #[test]
    fn outside_click_hit_test_respects_root_and_owned_popup_region() {
        // SAFETY: restores thread DPI context before returning; creates temporary
        // off-screen non-activating test windows owned solely by this test thread.
        let prev_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        // SAFETY: creates a temporary off-screen root test window owned by this thread.
        let root_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -10_000,
                -10_000,
                120,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let root = OwnedWindow(root_hwnd);
        // SAFETY: creates a temporary off-screen owned sub-popup window on this thread.
        let sub_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -9_880,
                -10_000,
                160,
                160,
                Some(root.0),
                None,
                None,
                None,
            )
            .unwrap()
        };
        let sub = OwnedWindow(sub_hwnd);

        // Hidden root never triggers dismissal.
        assert!(!should_dismiss_for_click(
            root.0,
            sub.0,
            POINT { x: 0, y: 0 }
        ));

        // SAFETY: off-screen non-activating show does not disturb desktop focus.
        unsafe {
            let _ = ShowWindow(root.0, SW_SHOWNA);
            let _ = ShowWindow(sub.0, SW_SHOWNA);
            let top_band = CreateRectRgn(0, 0, 160, 60);
            let corner = CreateRectRgn(80, 80, 160, 160);
            let _ = CombineRgn(Some(top_band), Some(top_band), Some(corner), RGN_OR);
            let _ = DeleteObject(corner.into());
            assert_ne!(SetWindowRgn(sub.0, Some(top_band), false), 0);
        }

        // Click inside root menu -> stay open.
        assert!(!should_dismiss_for_click(
            root.0,
            sub.0,
            POINT {
                x: -9_950,
                y: -9_900
            }
        ));
        // Click inside cascading submenu's non-empty region -> stay open.
        assert!(!should_dismiss_for_click(
            root.0,
            sub.0,
            POINT {
                x: -9_850,
                y: -9_970
            }
        ));
        // Click inside submenu's bounding box cutout (outside its region) -> dismiss.
        assert!(should_dismiss_for_click(
            root.0,
            sub.0,
            POINT {
                x: -9_860,
                y: -9_900
            }
        ));
        // Click completely outside both -> dismiss.
        assert!(should_dismiss_for_click(
            root.0,
            sub.0,
            POINT { x: 500, y: 500 }
        ));

        // Arm/disarm hook lifecycle cleans up completely.
        arm(root.0, sub.0);
        assert_eq!(TARGET_ROOT.get(), root.0);
        assert_eq!(TARGET_POPUP.get(), sub.0);
        assert!(!HOOK.get().0.is_null());

        // Disarming a different HWND does not clear the active target.
        disarm(sub.0);
        assert_eq!(TARGET_ROOT.get(), root.0);

        disarm(root.0);
        assert!(TARGET_ROOT.get().0.is_null());
        assert!(TARGET_POPUP.get().0.is_null());
        assert!(HOOK.get().0.is_null());

        // SAFETY: hide before drop and restore original DPI awareness.
        unsafe {
            let _ = ShowWindow(sub.0, SW_HIDE);
            let _ = ShowWindow(root.0, SW_HIDE);
            if !prev_dpi.0.is_null() {
                SetThreadDpiAwarenessContext(prev_dpi);
            }
        }
    }
}
