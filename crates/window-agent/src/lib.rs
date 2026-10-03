//! Window-thread adapter for the lab host. Never installs a desktop-wide hook.
use std::{cell::Cell, mem::size_of, sync::OnceLock};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_TIMEOUT, WPARAM,
        },
        Graphics::Gdi::{
            ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromWindow,
        },
        System::{
            LibraryLoader::*,
            Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        },
        UI::{
            HiDpi::PhysicalToLogicalPointForPerMonitorDPI,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};
const ID: usize = 0x41525731;
const OK: isize = 0x41525731;
struct State {
    width: i32,
    height: i32,
    owner: HANDLE,
    min_width: Cell<i32>,
    min_height: Cell<i32>,
}
fn message() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("AnyRemote.WindowAgent.v1")) })
}
// Wire sizes are physical pixels. A system-DPI-aware APP receives window
// messages in its own virtualized coordinates, including WINDOWPOS sizes.
unsafe fn logical_size(h: HWND, state: &State) -> Option<(i32, i32)> {
    unsafe {
        let mut origin = POINT::default();
        let mut extent = POINT {
            x: state.width,
            y: state.height,
        };
        if PhysicalToLogicalPointForPerMonitorDPI(Some(h), &mut origin).as_bool()
            && PhysicalToLogicalPointForPerMonitorDPI(Some(h), &mut extent).as_bool()
        {
            Some(((extent.x - origin.x).max(1), (extent.y - origin.y).max(1)))
        } else {
            None
        }
    }
}
unsafe fn margins(h: HWND) -> (i32, i32) {
    unsafe {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        if GetWindowRect(h, &mut outer).is_err() || GetClientRect(h, &mut client).is_err() {
            return (0, 0);
        }
        (
            (outer.right - outer.left - client.right + client.left).clamp(0, 256),
            (outer.bottom - outer.top - client.bottom + client.top).clamp(0, 256),
        )
    }
}
unsafe fn client_offset(h: HWND) -> (i32, i32) {
    unsafe {
        let mut outer = RECT::default();
        let mut origin = POINT::default();
        if GetWindowRect(h, &mut outer).is_ok() && ClientToScreen(h, &mut origin).as_bool() {
            (
                (origin.x - outer.left).clamp(0, 256),
                (origin.y - outer.top).clamp(0, 256),
            )
        } else {
            (0, 0)
        }
    }
}
unsafe extern "system" fn subclass(
    h: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        let owner = (*(data as *const State)).owner;
        let dead = WaitForSingleObject(owner, 0) != WAIT_TIMEOUT;
        if msg == WM_NCDESTROY || dead || (msg == message() && wp.0 == 0) {
            let _ = RemoveWindowSubclass(h, Some(subclass), ID);
            let _ = CloseHandle(owner);
            drop(Box::from_raw(data as *mut State));
            return if msg == message() {
                LRESULT(OK)
            } else {
                DefSubclassProc(h, msg, wp, lp)
            };
        }
        if msg == message() {
            let state = &mut *(data as *mut State);
            let width = lp.0 as u32 & 0xffff;
            let height = (lp.0 as u32 >> 16) & 0xffff;
            if (1..=4096).contains(&width) && (1..=4096).contains(&height) {
                state.width = width as i32;
                state.height = height as i32;
                return LRESULT(OK);
            }
            return LRESULT(0);
        }
        let result = DefSubclassProc(h, msg, wp, lp);
        let mut current = 0;
        if !windows::Win32::UI::Shell::GetWindowSubclass(h, Some(subclass), ID, Some(&mut current))
            .as_bool()
            || current != data
        {
            return result;
        }
        let state = &*(data as *const State);
        if msg != WM_GETMINMAXINFO && msg != WM_WINDOWPOSCHANGING {
            return result;
        }
        let Some((width, height)) = logical_size(h, state) else {
            return result;
        };
        if msg == WM_GETMINMAXINFO && lp.0 != 0 {
            let (x, y) = margins(h);
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            state.min_width.set(info.ptMinTrackSize.x);
            state.min_height.set(info.ptMinTrackSize.y);
            info.ptMaxSize.x = (width + x).max(info.ptMinTrackSize.x);
            info.ptMaxSize.y = (height + y).max(info.ptMinTrackSize.y);
            let (left, top) = client_offset(h);
            info.ptMaxPosition.x = -left;
            info.ptMaxPosition.y = -top;
        } else if msg == WM_WINDOWPOSCHANGING
            && lp.0 != 0
            && IsZoomed(h).as_bool()
            && !IsIconic(h).as_bool()
        {
            let pos = &mut *(lp.0 as *mut WINDOWPOS);
            let (x, y) = margins(h);
            if !pos.flags.contains(SWP_NOSIZE) {
                pos.cx = (width + x).max(state.min_width.get());
                pos.cy = (height + y).max(state.min_height.get());
            }
            if !pos.flags.contains(SWP_NOMOVE) {
                let mut m = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut m).as_bool()
                {
                    let (left, top) = client_offset(h);
                    pos.x = m.rcWork.left - left;
                    pos.y = m.rcWork.top - top;
                }
            }
        }
        result
    }
}
/// # Safety
/// Called only by Windows for WH_CALLWNDPROC on the selected GUI thread.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AnyRemoteWindowHook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && lp.0 != 0 {
            let c = &*(lp.0 as *const CWPSTRUCT);
            if c.message == message() && c.wParam.0 > 0 {
                // Install on this message's owning thread, as required by SetWindowSubclass.
                let width = c.lParam.0 as u32 & 0xffff;
                let height = (c.lParam.0 as u32 >> 16) & 0xffff;
                if (1..=4096).contains(&width) && (1..=4096).contains(&height) {
                    // A second attach is an update, not a second allocation.
                    let mut old = 0;
                    if !windows::Win32::UI::Shell::GetWindowSubclass(
                        c.hwnd,
                        Some(subclass),
                        ID,
                        Some(&mut old),
                    )
                    .as_bool()
                        && let Ok(owner) =
                            OpenProcess(PROCESS_SYNCHRONIZE, false, c.wParam.0 as u32)
                    {
                        // The subclass must remain callable after an unexpected host exit.
                        // It removes itself on the next window event. This lab DLL stays
                        // pinned until the target process exits, including after detach.
                        let mut module = windows::Win32::Foundation::HMODULE::default();
                        let pinned = GetModuleHandleExW(
                            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                            windows::core::PCWSTR(AnyRemoteWindowHook as *const u16),
                            &mut module,
                        )
                        .is_ok();
                        let state = Box::into_raw(Box::new(State {
                            width: width as i32,
                            height: height as i32,
                            owner,
                            min_width: Cell::new(0),
                            min_height: Cell::new(0),
                        }));
                        if !pinned
                            || !SetWindowSubclass(c.hwnd, Some(subclass), ID, state as usize)
                                .as_bool()
                        {
                            let _ = CloseHandle(owner);
                            drop(Box::from_raw(state));
                        }
                    }
                }
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
