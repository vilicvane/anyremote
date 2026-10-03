//! Local viewer decoration only. Normal-window toggles preserve the content rectangle.
use anyhow::{Context, Result, ensure};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::{
        HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
        WindowsAndMessaging::*,
    },
};

pub fn style(hidden: bool) -> WINDOW_STYLE {
    if hidden {
        WS_OVERLAPPEDWINDOW & !(WS_CAPTION | WS_THICKFRAME)
    } else {
        WS_OVERLAPPEDWINDOW
    }
}
pub fn capabilities(
    hwnd: HWND,
    hidden: bool,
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
            | if resize && !hidden {
                WS_THICKFRAME.0
            } else {
                0
            };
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
        let old = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let mask = (WS_CAPTION | WS_THICKFRAME).0;
        let new = if hidden { old & !mask } else { old | mask };
        let mut outer = client;
        AdjustWindowRectExForDpi(
            &mut outer,
            WINDOW_STYLE(new),
            false,
            WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32),
            GetDpiForWindow(hwnd),
        )?;
        SetWindowLongW(hwnd, GWL_STYLE, new as i32);
        ensure!(
            GetWindowLongW(hwnd, GWL_STYLE) as u32 == new,
            "viewer style update failed"
        );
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
            SetWindowLongW(hwnd, GWL_STYLE, old as i32);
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
    #[test]
    fn toggling_hidden_native_frame_preserves_client_rectangle() {
        unsafe {
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let h = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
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
            set_hidden(h, true).unwrap();
            assert_eq!(
                GetWindowLongW(h, GWL_STYLE) as u32 & (WS_CAPTION | WS_THICKFRAME).0,
                0
            );
            assert_eq!(geometry(), before);
            set_hidden(h, false).unwrap();
            assert_eq!(geometry(), before);
            DestroyWindow(h).unwrap();
            SetThreadDpiAwarenessContext(previous);
        }
    }
}
