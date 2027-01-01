//! Invisible, non-activating 1x1 topmost STA owner window for Windows
//! `webauthn.dll` ceremonies (`WebAuthNAuthenticatorMakeCredential` /
//! `WebAuthNAuthenticatorGetAssertion`).
//!
//! `CredentialUIBroker.exe` requires a live, visible (`IsWindowVisible == true`)
//! owner HWND serviced by an STA message pump so Windows Security opens cleanly
//! in the foreground on the active monitor. Using `WS_EX_LAYERED` with
//! `LWA_ALPHA = 0` + `WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE |
//! WS_EX_TOPMOST` keeps the anchor completely invisible, click-through, free of
//! taskbar/Alt-Tab entries, and non-activating while avoiding any intermediate
//! AnyRemote confirmation popup.
use anyremote_windows_passkey::Reject;
use std::time::Instant;
use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_CLASS_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT,
            WAIT_FAILED, WPARAM,
        },
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
            MonitorFromPoint, MonitorFromWindow,
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::GetModuleHandleW,
        },
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

pub(super) struct Window {
    hwnd: HWND,
    _apartment: Apartment,
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx on this owner thread.
        unsafe { CoUninitialize() };
    }
}

fn anchor_point() -> (i32, i32) {
    // SAFETY: read-only Win32 foreground/monitor queries on this thread.
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() && IsWindowVisible(fg).as_bool() && !IsIconic(fg).as_bool() {
            let mut rect = RECT::default();
            if GetWindowRect(fg, &mut rect).is_ok()
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                let mut cx = rect.left + (rect.right - rect.left) / 2;
                let mut cy = rect.top + (rect.bottom - rect.top) / 2;
                let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !monitor.0.is_null() && GetMonitorInfoW(monitor, &mut info).as_bool() {
                    let work = info.rcWork;
                    cx = cx.clamp(work.left, (work.right - 1).max(work.left));
                    cy = cy.clamp(work.top, (work.bottom - 1).max(work.top));
                }
                return (cx, cy);
            }
        }
        let mut cursor = POINT::default();
        if GetCursorPos(&mut cursor).is_ok() {
            let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !monitor.0.is_null() && GetMonitorInfoW(monitor, &mut info).as_bool() {
                let work = info.rcWork;
                return (
                    work.left + (work.right - work.left) / 2,
                    work.top + (work.bottom - work.top) / 2,
                );
            }
        }
    }
    (0, 0)
}

impl Window {
    pub(super) fn new() -> Result<Self, Reject> {
        // SAFETY: dedicated STA thread with one owned message pump.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|_| Reject::Unsupported)?;
        let apartment = Apartment;

        let class_name = w!("AnyRemotePasskeyOwner");
        let (x, y) = anchor_point();
        // SAFETY: registers a process-local window class using static
        // `DefWindowProcW`, creates one owned 1x1 zero-alpha topmost popup,
        // and destroys it on any initialization error.
        let hwnd = unsafe {
            let module = GetModuleHandleW(None).map_err(|_| Reject::Unsupported)?;
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: module.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                let err = windows::core::Error::from_thread();
                if err.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                    return Err(Reject::Unsupported);
                }
            }
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST,
                class_name,
                w!(""),
                WS_POPUP,
                x,
                y,
                1,
                1,
                None,
                None,
                Some(module.into()),
                None,
            )
            .map_err(|_| Reject::Unsupported)?;

            if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
                let _ = DestroyWindow(hwnd);
                return Err(Reject::Unsupported);
            }
            // Use `SetWindowPos(..., SWP_SHOWWINDOW | SWP_NOACTIVATE)` rather
            // than `ShowWindow` so inherited `STARTF_USESHOWWINDOW / SW_HIDE`
            // never leaves the anchor invisible to `CredentialUIBroker`.
            if SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                1,
                1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
            .is_err()
                || !IsWindowVisible(hwnd).as_bool()
            {
                let _ = DestroyWindow(hwnd);
                return Err(Reject::Unsupported);
            }
            hwnd
        };

        Ok(Self {
            hwnd,
            _apartment: apartment,
        })
    }

    pub(super) fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub(super) fn hide(&self) {
        // SAFETY: called on the owner thread while the HWND is live.
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub(super) fn pump(&self, wake: &[HANDLE], deadline: Option<Instant>) -> Result<(), Reject> {
        // SAFETY: this thread owns the window, message queue, and wake handles.
        unsafe {
            let mut msg = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    return Err(Reject::Cancelled);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let wait = deadline.map_or(u32::MAX, |end| {
                end.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(u32::MAX - 1)) as u32
            });
            if MsgWaitForMultipleObjectsEx(Some(wake), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(Reject::Cancelled);
            }
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: no worker still uses this HWND; destroyed once on its STA
        // thread before `_apartment` invokes `CoUninitialize`.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwards all window messages directly to standard Win32 default handling.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
