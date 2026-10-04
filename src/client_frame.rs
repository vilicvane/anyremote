//! Local viewer decoration only. Normal-window toggles preserve the content rectangle.
use anyhow::{Context, Result, ensure};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{Dwm::*, Gdi::ClientToScreen},
    UI::{
        HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi},
        WindowsAndMessaging::*,
    },
};

pub fn style(_hidden: bool) -> WINDOW_STYLE {
    // Hide only the caption layout, not DWM's frame or native resize capability.
    WS_OVERLAPPEDWINDOW
}

pub fn configure(hwnd: HWND) {
    unsafe {
        // Optional Windows 11 decorations; Windows 10 keeps its native frame.
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            4,
        );
        let color = DWMWA_COLOR_DEFAULT;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&color as *const u32).cast(), 4);
    }
}

pub fn adjust_rect(
    rect: &mut RECT,
    style: WINDOW_STYLE,
    ex: WINDOW_EX_STYLE,
    dpi: u32,
    hidden: bool,
) -> Result<()> {
    let top = rect.top;
    unsafe {
        AdjustWindowRectExForDpi(rect, style, false, ex, dpi)?;
    }
    if hidden {
        rect.top = top - 1;
    }
    Ok(())
}

/// Preserve native side/bottom borders and one physical top border pixel.
/// On maximize, use the native frame inset so content starts at the work area.
pub unsafe fn nonclient(hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let rect = if wp.0 != 0 {
            &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
        } else {
            &mut *(lp.0 as *mut RECT)
        };
        let before = *rect;
        let _ = DefWindowProcW(hwnd, WM_NCCALCSIZE, wp, lp);
        let inset = if IsZoomed(hwnd).as_bool() {
            rect.left - before.left
        } else {
            1
        };
        rect.top = before.top + inset;
        LRESULT(0)
    }
}

pub fn hit_test(hwnd: HWND, point: POINT) -> Option<LRESULT> {
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if style & WS_THICKFRAME.0 == 0 || IsZoomed(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r).is_err() {
            return None;
        }
        let mut p = POINT::default();
        if !ClientToScreen(hwnd, &mut p).as_bool() {
            return None;
        }
        let x = point.x - p.x;
        let y = point.y - p.y;
        if x >= 0 && y >= 0 && x < r.right && y < r.bottom {
            return None;
        }
        let grip = GetSystemMetricsForDpi(SM_CXSIZEFRAME, GetDpiForWindow(hwnd))
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, GetDpiForWindow(hwnd));
        let left = x < 0;
        let right = x >= r.right;
        let top = y < 0;
        let bottom = y >= r.bottom;
        let hit = if (left && y < grip) || (top && x < grip) {
            HTTOPLEFT
        } else if (right && y < grip) || (top && x >= r.right - grip) {
            HTTOPRIGHT
        } else if (left && y >= r.bottom - grip) || (bottom && x < grip) {
            HTBOTTOMLEFT
        } else if (right && y >= r.bottom - grip) || (bottom && x >= r.right - grip) {
            HTBOTTOMRIGHT
        } else if left {
            HTLEFT
        } else if right {
            HTRIGHT
        } else if top {
            HTTOP
        } else if bottom {
            HTBOTTOM
        } else {
            HTCLIENT
        };
        Some(LRESULT(hit as isize))
    }
}
pub fn capabilities(
    hwnd: HWND,
    _hidden: bool,
    minimize: bool,
    maximize: bool,
    resize: bool,
) -> Result<()> {
    unsafe {
        let old = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let mask = (WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_THICKFRAME).0;
        let new = (old & !mask)
            | if minimize { WS_MINIMIZEBOX.0 } else { 0 }
            | if maximize { WS_MAXIMIZEBOX.0 } else { 0 }
            | if resize { WS_THICKFRAME.0 } else { 0 };
        if old != new {
            SetWindowLongW(hwnd, GWL_STYLE, new as i32);
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_FRAMECHANGED,
            )?;
        }
        Ok(())
    }
}
pub fn set_hidden(hwnd: HWND, hidden: bool) -> Result<()> {
    unsafe {
        let maximized = IsZoomed(hwnd).as_bool();
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client)?;
        let mut origin = POINT::default();
        ensure!(
            ClientToScreen(hwnd, &mut origin).as_bool(),
            "read viewer client origin"
        );
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let mut outer = client;
        adjust_rect(
            &mut outer,
            WINDOW_STYLE(style),
            WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32),
            GetDpiForWindow(hwnd),
            hidden,
        )?;
        let result = SetWindowPos(
            hwnd,
            None,
            origin.x + outer.left,
            origin.y + outer.top,
            outer.right - outer.left,
            outer.bottom - outer.top,
            SWP_NOZORDER
                | SWP_NOACTIVATE
                | SWP_FRAMECHANGED
                | if maximized {
                    SWP_NOMOVE | SWP_NOSIZE
                } else {
                    SET_WINDOW_POS_FLAGS(0)
                },
        );
        if let Err(error) = result {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE,
            );
            return Err(error).context("apply viewer frame geometry");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        },
        core::w,
    };
    unsafe extern "system" fn frame_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            if m == WM_NCCALCSIZE && GetWindowLongPtrW(h, GWLP_USERDATA) != 0 {
                nonclient(h, w, l)
            } else {
                DefWindowProcW(h, m, w, l)
            }
        }
    }
    #[test]
    fn toggling_hidden_native_frame_preserves_client_rectangle() {
        unsafe {
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let class = WNDCLASSW {
                lpfnWndProc: Some(frame_proc),
                lpszClassName: w!("AnyRemoteFrameGeometryTest"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let h = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("AnyRemoteFrameGeometryTest"),
                w!("Frame geometry test"),
                style(false),
                100,
                100,
                800,
                500,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let geometry = || {
                let mut r = RECT::default();
                GetClientRect(h, &mut r).unwrap();
                let mut p = POINT::default();
                assert!(ClientToScreen(h, &mut p).as_bool());
                [p.x, p.y, r.right, r.bottom]
            };
            let before = geometry();
            SetWindowLongPtrW(h, GWLP_USERDATA, 1);
            set_hidden(h, true).unwrap();
            assert_eq!(
                GetWindowLongW(h, GWL_STYLE) as u32 & (WS_CAPTION | WS_THICKFRAME).0,
                (WS_CAPTION | WS_THICKFRAME).0
            );
            assert_eq!(geometry(), before);
            let mut bounds = RECT::default();
            GetWindowRect(h, &mut bounds).unwrap();
            assert_eq!(before[1] - bounds.top, 1, "top border is outside content");
            assert_eq!(
                hit_test(
                    h,
                    POINT {
                        x: before[0] + 20,
                        y: before[1] - 1
                    }
                ),
                Some(LRESULT(HTTOP as isize))
            );
            assert_eq!(
                hit_test(
                    h,
                    POINT {
                        x: before[0],
                        y: before[1]
                    }
                ),
                None,
                "first content pixel remains interactive"
            );
            SetWindowLongPtrW(h, GWLP_USERDATA, 0);
            set_hidden(h, false).unwrap();
            assert_eq!(geometry(), before);
            DestroyWindow(h).unwrap();
            SetThreadDpiAwarenessContext(previous);
        }
    }
}
