//! Opt-in interactive Win10/Win11 compatibility probes & regression tests for:
//! 1. Capturing owned modal dialogs (`GW_OWNER`), `WS_EX_TOOLWINDOW` popups, and
//!    Win32 `#32768` popup menus via WGC vs `PrintWindow(PW_RENDERFULLCONTENT)`.
//! 2. Launching a `TokenPolicy::RequireNonElevatedUiAccess` host process from
//!    Session 0 (`NT AUTHORITY\SYSTEM`) into an interactive user session.
#![cfg(windows)]

use anyremote_windows_capture::{Capture, Options, Target};
use anyremote_windows_graphics::{Device, DevicePolicy};
use anyremote_windows_session::{LaunchOptions, Session, TokenPolicy, enumerate};
use std::{
    ffi::OsStr,
    io::Write as _,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

fn trace(msg: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "[probe] {msg}");
    let _ = err.flush();
}

#[repr(C)]
struct ExceptionRecord {
    code: u32,
    flags: u32,
    next: *const ExceptionRecord,
    address: *const std::ffi::c_void,
    num_params: u32,
}

#[repr(C)]
struct ExceptionPointers {
    record: *const ExceptionRecord,
    _context: *const std::ffi::c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AddVectoredExceptionHandler(
        first: u32,
        handler: unsafe extern "system" fn(*mut ExceptionPointers) -> i32,
    ) -> *mut std::ffi::c_void;
}

unsafe extern "system" fn log_veh(info: *mut ExceptionPointers) -> i32 {
    if !info.is_null() {
        // SAFETY: OS-provided exception record pointer inside VEH callback.
        unsafe {
            let rec = (*info).record;
            if !rec.is_null() {
                let code = (*rec).code;
                let flags = (*rec).flags;
                let addr = (*rec).address;
                let mut hmod = HMODULE::default();
                let mut mod_name = String::from("<unknown>");
                if GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                        | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    PCWSTR(addr.cast()),
                    &mut hmod,
                )
                .is_ok()
                {
                    let mut buf = [0u16; 260];
                    let len = GetModuleFileNameW(Some(hmod), &mut buf) as usize;
                    if len > 0 {
                        mod_name = String::from_utf16_lossy(&buf[..len]);
                    }
                }
                trace(&format!(
                    "VEH exception code=0x{code:08x} flags=0x{flags:x} addr={addr:?} module={mod_name}"
                ));
            }
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}
use windows::{
    Win32::{
        Foundation::{
            COLORREF, CloseHandle, HANDLE, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, RECT,
            WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
        },
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateCompatibleDC, CreateDIBSection,
            CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint, FillRect,
            InvalidateRect, PAINTSTRUCT, SelectObject, UpdateWindow,
        },
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        System::{
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                GetModuleHandleExW,
            },
            Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken},
        },
        UI::WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
            DestroyWindow, DispatchMessageW, FindWindowW, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
            GetMessageW, GetWindow, GetWindowLongW, GetWindowRect, IsWindow, MF_STRING, MSG,
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
            PostMessageW, PostThreadMessageW, QS_ALLINPUT, RegisterClassW, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow,
            SetWindowPos, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
            TrackPopupMenuEx, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
            WM_CANCELMODE, WM_PAINT, WM_QUIT, WNDCLASSW, WS_CAPTION, WS_EX_TOOLWINDOW,
            WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
        },
    },
    core::{PCWSTR, w},
};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const DS_MODALFRAME_BIT: u32 = 0x0000_0080;

const WM_OPEN_MENU: u32 = WM_APP + 10;
const WM_CLOSE_ALL: u32 = WM_APP + 11;
const WM_CAPTURE_WAKE: u32 = WM_APP + 12;

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

unsafe extern "system" fn paint_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        // SAFETY: hwnd belongs to this test process; brush/DC lifecycle is paired.
        unsafe {
            let color = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as u32;
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(COLORREF(color));
            FillRect(dc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
        }
        return LRESULT(0);
    }
    // SAFETY: default processing for unhandled window messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn show_and_paint(hwnd: HWND, bgr: u32) {
    // SAFETY: hwnd is owned by this test thread.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            bgr as isize,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
        let _ = UpdateWindow(hwnd);
    }
}

fn pump_until(deadline: Instant) -> bool {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return false;
    }
    // SAFETY: message pump on current test thread only.
    unsafe {
        let wait = MsgWaitForMultipleObjectsEx(
            None,
            rem.as_millis().max(1) as u32,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        if wait == WAIT_TIMEOUT || wait == WAIT_FAILED {
            return false;
        }
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
    true
}

fn probe_print_window(hwnd: HWND) -> serde_json::Value {
    // SAFETY: synchronous PrintWindow capture into a private DIB section owned here.
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return serde_json::json!({"ok": false, "error": "GetWindowRect failed"});
        }
        let w = (rect.right - rect.left).max(0) as u32;
        let h = (rect.bottom - rect.top).max(0) as u32;
        if w == 0 || h == 0 {
            return serde_json::json!({"ok": false, "error": "zero rect"});
        }
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return serde_json::json!({"ok": false, "error": "CreateCompatibleDC failed"});
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return serde_json::json!({"ok": false, "error": "CreateDIBSection failed"});
        };
        let old = SelectObject(dc, bmp.into());
        let ok = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let mut non_zero = 0usize;
        let mut sample_center = [0u8; 4];
        if ok && !bits.is_null() {
            let slice = std::slice::from_raw_parts(bits.cast::<u8>(), (w * h * 4) as usize);
            non_zero = slice
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| *p != &[0, 0, 0, 0])
                .count();
            let cx = (w / 2) as usize;
            let cy = (h / 2) as usize;
            let off = (cy * w as usize + cx) * 4;
            sample_center.copy_from_slice(&slice[off..off + 4]);
        }
        let _ = SelectObject(dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        serde_json::json!({
            "ok": ok,
            "size": [w, h],
            "non_zero_pixels": non_zero,
            "center_bgra": sample_center,
        })
    }
}

fn probe_target(name: &str, device: &Arc<Device>, hwnd: HWND) -> serde_json::Value {
    trace(&format!("{name}: querying styles/owner hwnd={:?}", hwnd));
    // SAFETY: read-only window property queries.
    let (style, exstyle, owner) = unsafe {
        (
            GetWindowLongW(hwnd, GWL_STYLE) as u32,
            GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
            GetWindow(hwnd, GW_OWNER).map(|h| h.0 as usize).unwrap_or(0),
        )
    };
    trace(&format!(
        "{name}: style=0x{style:08x} exstyle=0x{exstyle:08x} owner={owner}; running PrintWindow"
    ));
    let pw = probe_print_window(hwnd);
    trace(&format!("{name}: PrintWindow => {pw}"));
    // SAFETY: initializes this probe thread's Win32 message queue before WGC posts wakes.
    let capture_thread = unsafe {
        let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    trace(&format!("{name}: calling Capture::start_with_device"));
    let wgc = match Capture::start_with_device(
        device.clone(),
        Target::Window(hwnd),
        Options {
            allow_software: true,
            ..Default::default()
        },
        move || {
            // SAFETY: capture_thread queue is initialized; pointer-free wakeup.
            unsafe {
                let _ = PostThreadMessageW(capture_thread, WM_CAPTURE_WAKE, WPARAM(0), LPARAM(0));
            }
        },
    ) {
        Ok(mut cap) => {
            trace(&format!(
                "{name}: Capture::start_with_device Ok, waiting for frame"
            ));
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut got = None;
            while Instant::now() < deadline {
                match cap.try_frame() {
                    Ok(Some(frame)) => {
                        got = Some(serde_json::json!({
                            "start": "ok",
                            "frame": "ok",
                            "size": frame.size(),
                        }));
                        break;
                    }
                    Ok(None) => {
                        let _ = pump_until(deadline);
                    }
                    Err(e) => {
                        got = Some(serde_json::json!({
                            "start": "ok",
                            "frame": "err",
                            "kind": format!("{:?}", e.kind()),
                            "error": format!("{e:#}"),
                        }));
                        break;
                    }
                }
            }
            let res = got.unwrap_or_else(|| serde_json::json!({"start": "ok", "frame": "timeout"}));
            trace(&format!("{name}: WGC result => {res}; dropping cap"));
            drop(cap);
            trace(&format!("{name}: dropped cap"));
            res
        }
        Err(e) => {
            let res = serde_json::json!({
                "start": "err",
                "kind": format!("{:?}", e.kind()),
                "error": format!("{e:#}"),
            });
            trace(&format!("{name}: WGC start Err => {res}"));
            res
        }
    };
    serde_json::json!({
        "name": name,
        "hwnd": hwnd.0 as usize,
        "style": format!("0x{style:08x}"),
        "exstyle": format!("0x{exstyle:08x}"),
        "owner": owner,
        "wgc": wgc,
        "print_window": pw,
    })
}

#[test]
#[ignore = "interactive desktop probe for Win10/Win11 owned dialog & menu WGC vs PrintWindow"]
fn probe_owned_dialog_toolwindow_and_menu_capture() {
    // SAFETY: registers diagnostic VEH handler for this probe process only.
    unsafe {
        let _ = AddVectoredExceptionHandler(1, log_veh);
    }
    let only = std::env::var("ANYREMOTE_PROBE_TARGET").ok();
    let (tx, rx) = mpsc::sync_channel::<(usize, usize, usize, u32)>(1);
    let menu_done = Arc::new(Mutex::new(false));
    let menu_done_ui = Arc::clone(&menu_done);

    let ui_thread = std::thread::spawn(move || {
        // SAFETY: dedicated GUI thread owns all test HWNDs until exit.
        unsafe {
            let class_name = w!("AnyRemoteWin10PopupProbe");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(paint_proc),
                lpszClassName: class_name,
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            let root = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                w!("Probe Root"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                60,
                60,
                480,
                320,
                None,
                None,
                Some(HINSTANCE::default()),
                None,
            )
            .expect("create root");
            show_and_paint(root, 0x00cc6633);

            let dialog = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                w!("Save changes?"),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WINDOW_STYLE(DS_MODALFRAME_BIT) | WS_VISIBLE,
                140,
                140,
                320,
                180,
                Some(root),
                None,
                Some(HINSTANCE::default()),
                None,
            )
            .expect("create owned dialog");
            show_and_paint(dialog, 0x000088ff);

            let tool = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!("Tool Popup"),
                WS_POPUP | WS_VISIBLE,
                180,
                200,
                200,
                120,
                Some(root),
                None,
                Some(HINSTANCE::default()),
                None,
            )
            .expect("create owned toolwindow");
            show_and_paint(tool, 0x0044cc00);

            tx.send((
                root.0 as usize,
                dialog.0 as usize,
                tool.0 as usize,
                GetCurrentThreadId(),
            ))
            .unwrap();

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_OPEN_MENU {
                    let _ = SetForegroundWindow(root);
                    let menu = CreatePopupMenu().expect("CreatePopupMenu");
                    let _ = AppendMenuW(menu, MF_STRING, 1, w!("Open"));
                    let _ = AppendMenuW(menu, MF_STRING, 2, w!("Save"));
                    let _ = AppendMenuW(menu, MF_STRING, 3, w!("Exit"));
                    let _ = TrackPopupMenuEx(
                        menu,
                        (TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY | TPM_RETURNCMD).0,
                        120,
                        120,
                        root,
                        None,
                    );
                    let _ = DestroyMenu(menu);
                    *menu_done_ui.lock().unwrap() = true;
                } else if msg.message == WM_CLOSE_ALL {
                    for h in [tool, dialog, root] {
                        if IsWindow(Some(h)).as_bool() {
                            let _ = DestroyWindow(h);
                        }
                    }
                    break;
                } else {
                    DispatchMessageW(&msg);
                }
            }
            let _ = UnregisterClassW(class_name, Some(HINSTANCE::default()));
        }
    });

    let (root_raw, dialog_raw, tool_raw, ui_tid) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    trace(&format!(
        "UI windows created root={root_raw} dialog={dialog_raw} tool={tool_raw}"
    ));
    // Give DWM a brief moment to register initial composition surfaces.
    std::thread::sleep(Duration::from_millis(200));

    trace("creating Device::new(DevicePolicy::HardwareOrWarp)");
    let device = Device::new(DevicePolicy::HardwareOrWarp).expect("D3D11 device");
    // SAFETY: read-only feature level query on owned device.
    let fl = unsafe { device.raw().GetFeatureLevel() };
    trace(&format!(
        "Device created: kind={:?} feature_level=0x{:x}",
        device.kind(),
        fl.0
    ));
    let mut results = Vec::new();
    let want = |name: &str| only.as_deref().is_none_or(|v| v == name);
    if want("root") {
        results.push(probe_target("root", &device, HWND(root_raw as *mut _)));
    }
    if want("owned_dialog") {
        results.push(probe_target(
            "owned_dialog",
            &device,
            HWND(dialog_raw as *mut _),
        ));
    }
    if want("owned_toolwindow") {
        results.push(probe_target(
            "owned_toolwindow",
            &device,
            HWND(tool_raw as *mut _),
        ));
    }

    if want("popup_menu_32768") {
        // Trigger a live Win32 #32768 popup menu on the UI thread and probe it while open.
        // SAFETY: ui_tid is live; pointer-free WM_OPEN_MENU message.
        unsafe {
            let _ = PostThreadMessageW(ui_tid, WM_OPEN_MENU, WPARAM(0), LPARAM(0));
        }
        let menu_deadline = Instant::now() + Duration::from_secs(3);
        let mut menu_hwnd = None;
        while Instant::now() < menu_deadline {
            // SAFETY: read-only top-level lookup for #32768 popup menu.
            if let Ok(h) = unsafe { FindWindowW(w!("#32768"), None) }
                && !h.0.is_null()
            {
                menu_hwnd = Some(h);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if let Some(mh) = menu_hwnd {
            std::thread::sleep(Duration::from_millis(100));
            results.push(probe_target("popup_menu_32768", &device, mh));
            // Dismiss modal TrackPopupMenuEx loop cleanly.
            // SAFETY: posts WM_CANCELMODE to root so TrackPopupMenuEx returns.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(root_raw as *mut _)),
                    WM_CANCELMODE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        } else {
            results.push(serde_json::json!({
                "name": "popup_menu_32768",
                "error": "menu window #32768 did not appear within 3s"
            }));
        }

        let dismiss_dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dismiss_dl && !*menu_done.lock().unwrap() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // SAFETY: cleanly close test windows and terminate UI thread.
    unsafe {
        let _ = PostThreadMessageW(ui_tid, WM_CLOSE_ALL, WPARAM(0), LPARAM(0));
        let _ = PostThreadMessageW(ui_tid, WM_QUIT, WPARAM(0), LPARAM(0));
    }
    let _ = ui_thread.join();

    let report = serde_json::json!({
        "device_kind": format!("{:?}", device.kind()),
        "results": results,
    });
    println!("WIN10_POPUP_PROBE_JSON={report}");

    for entry in report["results"].as_array().expect("results array") {
        let name = entry["name"].as_str().unwrap_or("<unknown>");
        assert_eq!(
            entry["print_window"]["ok"].as_bool(),
            Some(true),
            "PrintWindow failed for {name}: {entry}"
        );
        assert!(
            entry["print_window"]["non_zero_pixels"]
                .as_u64()
                .unwrap_or(0)
                > 0,
            "PrintWindow returned blank pixels for {name}: {entry}"
        );
        match entry["wgc"]["start"].as_str() {
            Some("ok") => assert_eq!(
                entry["wgc"]["frame"].as_str(),
                Some("ok"),
                "WGC started for {name} without producing a frame: {entry}"
            ),
            Some("err") => assert_eq!(
                entry["wgc"]["kind"].as_str(),
                Some("InvalidArgument"),
                "WGC returned unexpected error kind for live {name}: {entry}"
            ),
            other => panic!("unexpected WGC status {other:?} for {name}: {entry}"),
        }
    }
}

fn enable_system_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: enables own LocalSystem privileges if held.
    unsafe {
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return;
        }
        for name in [
            "SeTcbPrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
        ] {
            let wname = wide(name);
            let mut luid = Default::default();
            if LookupPrivilegeValueW(None, PCWSTR(wname.as_ptr()), &mut luid).is_ok() {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
            }
        }
        let _ = CloseHandle(token);
    }
}

#[test]
#[ignore = "requires NT AUTHORITY\\SYSTEM in Session 0 to probe Session::launch(RequireNonElevatedUiAccess)"]
fn probe_session_launch_uiaccess_from_system() {
    enable_system_privileges();
    let sessions = enumerate().expect("enumerate WTS sessions");
    let mut reports = Vec::new();
    for snap in sessions {
        let sid = snap.session_id;
        let open_res = Session::open(sid);
        match open_res {
            Err(err) => {
                reports.push(serde_json::json!({
                    "session_id": sid,
                    "state": format!("{:?}", snap.state),
                    "lock": format!("{:?}", snap.lock),
                    "open_err": format!("{err:#}"),
                }));
            }
            Ok(session) => {
                let mut results = serde_json::Map::new();
                for (label, policy) in [
                    (
                        "require_non_elevated_uiaccess",
                        TokenPolicy::RequireNonElevatedUiAccess,
                    ),
                    ("require_non_elevated", TokenPolicy::RequireNonElevated),
                    ("session_primary", TokenPolicy::SessionPrimary),
                ] {
                    let mut opts = LaunchOptions::new(r"C:\Windows\System32\cmd.exe");
                    opts.args = vec!["/c".into(), "exit".into(), "0".into()];
                    opts.create_no_window = true;
                    opts.token_policy = policy;
                    match session.launch(&opts) {
                        Ok(proc) => {
                            let code = proc.wait(Duration::from_secs(5)).ok().flatten();
                            results.insert(
                                label.into(),
                                serde_json::json!({"ok": true, "pid": proc.identity().pid, "exit": code}),
                            );
                        }
                        Err(err) => {
                            results.insert(
                                label.into(),
                                serde_json::json!({"ok": false, "error": format!("{err:#}")}),
                            );
                        }
                    }
                }
                reports.push(serde_json::json!({
                    "session_id": sid,
                    "state": format!("{:?}", snap.state),
                    "lock": format!("{:?}", snap.lock),
                    "user_sid": session.identity().user_sid,
                    "launches": results,
                }));
            }
        }
    }
    println!(
        "WIN10_LAUNCH_PROBE_JSON={}",
        serde_json::json!({ "sessions": reports })
    );
}
