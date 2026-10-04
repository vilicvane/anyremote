//! Event-driven native control oracle for separating APP rendering latency from
//! the remoting pipeline. Odd UTF-16 lengths paint black; even lengths white.
#![windows_subsystem = "windows"]
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::EM_SETSEL, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CREATE => {
                if let Ok(edit) = CreateWindowExW(
                    WS_EX_CLIENTEDGE,
                    w!("EDIT"),
                    w!(""),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32),
                    0,
                    0,
                    800,
                    180,
                    Some(hwnd),
                    Some(HMENU(100usize as *mut _)),
                    None,
                    None,
                ) {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, edit.0 as isize);
                }
                LRESULT(0)
            }
            WM_SIZE => {
                let edit = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let _ = SetWindowPos(
                    edit,
                    None,
                    0,
                    0,
                    r.right,
                    r.bottom / 3,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_DPICHANGED if l.0 != 0 => {
                let r = &*(l.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_COMMAND if (w.0 >> 16) as u32 == EN_CHANGE => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut p = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut p);
                let edit = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
                let units = GetWindowTextLengthW(edit);
                let brush = CreateSolidBrush(COLORREF(if units % 2 == 0 { 0xffffff } else { 0 }));
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(dc, &r, brush);
                // Read-only diagnostics distinguish APP painting from capture
                // or codec failures. Nonzero handles encode value + 1.
                let _ = SetPropW(
                    hwnd,
                    w!("AnyRemotePaintedUnits"),
                    Some(HANDLE((units as usize + 1) as *mut _)),
                );
                let pixel = GetPixel(dc, r.right / 2, r.bottom / 2).0;
                let _ = SetPropW(
                    hwnd,
                    w!("AnyRemotePaintedPixel"),
                    Some(HANDLE((u64::from(pixel) + 1) as usize as *mut _)),
                );
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(hwnd, &p);
                let _ = GdiFlush();
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}
fn main() -> windows::core::Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: w!("AnyRemoteNativeVideoLatency"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            w!("AnyRemote video latency - Native"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            40,
            40,
            1000,
            800,
            None,
            None,
            Some(instance),
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            if m.message == WM_KEYDOWN && m.wParam.0 == 65 && GetKeyState(VK_CONTROL.0 as i32) < 0 {
                SendMessageW(m.hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                continue;
            }
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    Ok(())
}
