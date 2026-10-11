#![windows_subsystem = "windows"]
use anyremote_tray_probe::{images::*, *};
use std::cell::Cell;
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
thread_local! {static VERSION:Cell<u32>=const {Cell::new(0)};static GUID_MODE:Cell<bool>=const {Cell::new(false)};}
fn data(window: HWND) -> NOTIFYICONDATAW {
    let guid = GUID_MODE.with(Cell::get);
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ICON_ID,
        uFlags: if guid {
            NIF_GUID
        } else {
            NOTIFY_ICON_DATA_FLAGS(0)
        },
        guidItem: ICON_GUID,
        ..Default::default()
    }
}
unsafe fn call(window: HWND, action: usize) -> anyhow::Result<()> {
    unsafe {
        let mut d = data(window);
        let mut icon = None;
        let operation = match action {
            0 | 3 => {
                let image = colored_icon(if action == 0 { 75 } else { 210 })?;
                log(
                    serde_json::json!({"kind":"oracle_icon","action":action,"pixels":copy_icon(image.0)?}),
                );
                d.hIcon = image.0;
                d.uFlags |= NIF_ICON;
                icon = Some(image);
                if action == 0 {
                    d.uFlags |= NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP | NIF_STATE;
                    d.uCallbackMessage = CALLBACK;
                    d.dwStateMask = NIS_HIDDEN;
                    for (a, b) in d.szTip.iter_mut().zip("AnyRemote 托盘原始".encode_utf16()) {
                        *a = b;
                    }
                    NIM_ADD
                } else {
                    NIM_MODIFY
                }
            }
            1 => {
                d.Anonymous.uVersion = 4;
                NIM_SETVERSION
            }
            2 => {
                d.uFlags |= NIF_TIP;
                d.hIcon = HICON(std::ptr::dangling_mut());
                for (a, b) in d.szTip.iter_mut().zip("Changed 提示".encode_utf16()) {
                    *a = b;
                }
                NIM_MODIFY
            }
            4 | 5 => {
                d.uFlags |= NIF_STATE;
                d.dwStateMask = NIS_HIDDEN;
                d.dwState = if action == 4 {
                    NIS_HIDDEN
                } else {
                    NOTIFY_ICON_STATE(0)
                };
                NIM_MODIFY
            }
            6 => NIM_DELETE,
            7 => {
                let _ = ShowWindow(window, SW_HIDE);
                log(serde_json::json!({"kind":"hidden"}));
                return Ok(());
            }
            8 => {
                d.Anonymous.uVersion = 0;
                NIM_SETVERSION
            }
            _ => anyhow::bail!("unknown action"),
        };
        let ok = Shell_NotifyIconW(operation, &d).as_bool();
        log(
            serde_json::json!({"kind":"oracle_call","action":action,"operation":operation.0,"ok":ok}),
        );
        if ok && operation == NIM_SETVERSION {
            VERSION.with(|v| v.set(d.Anonymous.uVersion));
        }
        drop(icon);
        log(serde_json::json!({"kind":"original_destroyed","action":action}));
        anyhow::ensure!(ok, "Shell_NotifyIconW action {action}");
        Ok(())
    }
}
unsafe fn menu(window: HWND, x: i32, y: i32) -> anyhow::Result<()> {
    unsafe {
        let menu = CreatePopupMenu()?;
        AppendMenuW(menu, MF_STRING, 701, w!("Reopen original window"))?;
        AppendMenuW(menu, MF_STRING, 4093, w!("Update tooltip"))?;
        let _ = SetForegroundWindow(window);
        log(serde_json::json!({"kind":"menu_open","x":x,"y":y,"menu":menu.0 as usize}));
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            x,
            y,
            window,
            None,
        )
        .0 as u32;
        DestroyMenu(menu)?;
        log(serde_json::json!({"kind":"menu_selected","command":selected}));
        if selected == 701 {
            let _ = ShowWindow(window, SW_RESTORE);
            log(serde_json::json!({"kind":"reopened","reason":"menu","hwnd":window.0 as usize}));
        }
        if selected == 4093 {
            call(window, 2)?;
        }
        PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0))?;
        Ok(())
    }
}
unsafe extern "system" fn proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == ACTION {
            if let Err(e) = call(window, wp.0) {
                log(serde_json::json!({"kind":"error","message":e.to_string()}));
                return LRESULT(-1);
            }
            return LRESULT(0);
        }
        if msg == CALLBACK {
            let version = VERSION.with(Cell::get);
            let (event, id, x, y) = if version == 4 {
                (
                    lp.0 as u32 & 0xffff,
                    (lp.0 as u32 >> 16) & 0xffff,
                    wp.0 as u16 as i16 as i32,
                    (wp.0 >> 16) as u16 as i16 as i32,
                )
            } else {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                (lp.0 as u32, wp.0 as u32, pt.x, pt.y)
            };
            log(
                serde_json::json!({"kind":"callback","version":version,"event":event,"id":id,"x":x,"y":y,"wp":wp.0,"lp":lp.0}),
            );
            if id == ICON_ID
                && (if version == 4 {
                    event == NIN_SELECT || event == NIN_KEYSELECT
                } else {
                    event == WM_LBUTTONUP
                })
            {
                let _ = ShowWindow(window, SW_RESTORE);
                log(
                    serde_json::json!({"kind":"reopened","reason":"select","hwnd":window.0 as usize}),
                );
            }
            if id == ICON_ID
                && event
                    == if version == 4 {
                        WM_CONTEXTMENU
                    } else {
                        WM_RBUTTONUP
                    }
                && let Err(e) = menu(window, x, y)
            {
                log(serde_json::json!({"kind":"error","message":e.to_string()}));
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data(window));
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(window, msg, wp, lp)
    }
}
fn main() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    GUID_MODE.with(|v| v.set(std::env::args().any(|a| a == "guid")));
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("AnyRemoteTrayFixture"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        anyhow::ensure!(RegisterClassW(&wc) != 0, "class");
        let window = CreateWindowExW(
            WS_EX_APPWINDOW,
            wc.lpszClassName,
            w!("AnyRemote Tray Source — hide and reopen this same window"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            120,
            700,
            330,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        log(
            serde_json::json!({"kind":"window","hwnd":window.0 as usize,"pid":std::process::id(),"guid":GUID_MODE.with(Cell::get)}),
        );
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
