#![windows_subsystem = "windows"]
//! Lab-only Medium parent and High owned window. A named event opens the
//! already-elevated fixture, so repeated tests need no UAC interaction.
#[path = "../host_events.rs"]
mod host_events;
#[path = "../privileged_input.rs"]
#[allow(dead_code)]
mod privileged_input;
#[path = "../session.rs"]
#[allow(dead_code)]
mod session;
use anyhow::{Result, ensure};
use clap::Parser;
use std::{path::PathBuf, sync::Arc};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        Storage::FileSystem::*,
        System::{LibraryLoader::*, Threading::*},
        UI::{Controls::EM_SETSEL, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

const OPEN: u32 = WM_APP + 51;
const EXIT: u32 = WM_APP + 52;
const PUBLISH: u32 = WM_APP + 53;
#[derive(Parser)]
struct Args {
    #[arg(long, requires = "root")]
    medium_child: bool,
    #[arg(long)]
    root: Option<usize>,
    #[arg(long)]
    event: String,
    #[arg(long)]
    state_file: PathBuf,
}
struct State {
    owner: HWND,
    hwnd: HWND,
    edit: HWND,
    label: HWND,
    button: HWND,
    event: Arc<privileged_input::Handle>,
    out: PathBuf,
    high: bool,
    commits: u64,
    moving: bool,
    version: u64,
    font: HFONT,
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
unsafe fn publish(s: &mut State) -> Result<()> {
    unsafe {
        if s.edit.0.is_null() {
            return Ok(());
        }
        let mut text = vec![0u16; GetWindowTextLengthW(s.edit) as usize + 1];
        let n = GetWindowTextW(s.edit, &mut text) as usize;
        let mut edit = RECT::default();
        GetWindowRect(s.edit, &mut edit)?;
        let mut button = RECT::default();
        GetWindowRect(s.button, &mut button)?;
        s.version += 1;
        let report = serde_json::json!({"pid":std::process::id(),"integrity":privileged_input::integrity(GetCurrentProcess())?,"hwnd":s.hwnd.0 as usize,"owner":s.owner.0 as usize,"visible":IsWindowVisible(s.hwnd).as_bool(),"enabled":IsWindowEnabled(s.hwnd).as_bool(),"dpi":GetDpiForWindow(s.hwnd),"text":String::from_utf16_lossy(&text[..n]),"commits":s.commits,"version":s.version,"edit":[edit.left,edit.top,edit.right,edit.bottom],"button":[button.left,button.top,button.right,button.bottom],"moving":s.moving,"capture":GetCapture().0 as usize,"left_down":GetAsyncKeyState(1)<0});
        let pending = s.out.with_extension("pending");
        std::fs::write(&pending, serde_json::to_vec_pretty(&report)?)?;
        MoveFileExW(
            PCWSTR(wide(&pending.to_string_lossy()).as_ptr()),
            PCWSTR(wide(&s.out.to_string_lossy()).as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
        Ok(())
    }
}
unsafe fn layout(s: &mut State) {
    unsafe {
        if s.edit.0.is_null() {
            return;
        }
        let dpi = GetDpiForWindow(s.hwnd) as i32;
        let px = |n: i32| n * dpi / 96;
        let mut r = RECT::default();
        let _ = GetClientRect(s.hwnd, &mut r);
        let font = CreateFontW(
            -px(18),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        for control in [s.label, s.edit, s.button] {
            SendMessageW(
                control,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
        if !s.font.0.is_null() {
            let _ = DeleteObject(s.font.into());
        }
        s.font = font;
        let _ = MoveWindow(s.label, px(16), px(16), r.right - px(32), px(56), true);
        let _ = MoveWindow(
            s.edit,
            px(16),
            px(80),
            r.right - px(32),
            (r.bottom - px(150)).max(px(40)),
            true,
        );
        let _ = MoveWindow(
            s.button,
            px(16),
            (r.bottom - px(52)).max(px(130)),
            px(250),
            px(36),
            true,
        );
        let _ = PostMessageW(Some(s.hwnd), PUBLISH, WPARAM(0), LPARAM(0));
    }
}
unsafe extern "system" fn wnd(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let s = &mut *ptr;
        match msg {
            WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE => {
                s.moving = msg == WM_ENTERSIZEMOVE;
                let result = DefWindowProcW(hwnd, msg, wp, lp);
                let _ = publish(s);
                result
            }
            WM_MOVING | WM_SIZING => {
                let result = DefWindowProcW(hwnd, msg, wp, lp);
                let _ = publish(s);
                result
            }
            WM_SIZE => {
                layout(s);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                layout(s);
                LRESULT(0)
            }
            WM_COMMAND => {
                if wp.0 & 0xffff == 102 && wp.0 >> 16 == 0 {
                    if s.high {
                        s.commits += 1;
                        let _ = SetWindowTextW(
                            hwnd,
                            PCWSTR(
                                wide(&format!("Administrator helper - commits {}", s.commits))
                                    .as_ptr(),
                            ),
                        );
                    } else {
                        let _ = SetEvent(s.event.0);
                    }
                }
                let _ = PostMessageW(Some(hwnd), PUBLISH, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            OPEN => {
                if !s.owner.0.is_null() {
                    let mut r = RECT::default();
                    let _ = GetWindowRect(s.owner, &mut r);
                    let d = GetDpiForWindow(s.owner) as i32;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left + 40 * d / 96,
                        r.top + 60 * d / 96,
                        560 * d / 96,
                        330 * d / 96,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    let _ = EnableWindow(s.owner, false);
                }
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(Some(s.edit));
                let _ = publish(s);
                LRESULT(0)
            }
            PUBLISH => {
                let _ = publish(s);
                LRESULT(0)
            }
            WM_CLOSE if s.high => {
                let _ = ShowWindow(hwnd, SW_HIDE);
                if !s.owner.0.is_null() {
                    let _ = EnableWindow(s.owner, true);
                    let _ = SetForegroundWindow(s.owner);
                }
                let _ = publish(s);
                LRESULT(0)
            }
            WM_CLOSE | EXIT => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                if !s.owner.0.is_null() {
                    let _ = EnableWindow(s.owner, true);
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
fn run(a: Args) -> Result<()> {
    unsafe {
        ensure!(
            std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
            "dedicated VM only"
        );
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let high = a.root.is_some();
        let level = privileged_input::integrity(GetCurrentProcess())?;
        ensure!(
            if high && !a.medium_child {
                level >= 0x3000
            } else {
                level == 0x2000
            },
            "fixture launched with wrong integrity"
        );
        let event = Arc::new(privileged_input::Handle(CreateEventW(
            None,
            false,
            false,
            PCWSTR(wide(&a.event).as_ptr()),
        )?));
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wnd),
            hInstance: instance,
            lpszClassName: w!("AnyRemotePrivilegeFixture"),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "register fixture class");
        let mut state = Box::new(State {
            owner: HWND(a.root.unwrap_or(0) as *mut _),
            hwnd: HWND::default(),
            edit: HWND::default(),
            label: HWND::default(),
            button: HWND::default(),
            event: event.clone(),
            out: a.state_file,
            high,
            commits: 0,
            moving: false,
            version: 0,
            font: HFONT::default(),
        });
        let title = if a.medium_child {
            w!("Medium helper - commits 0")
        } else if high {
            w!("Administrator helper - commits 0")
        } else {
            w!("Ordinary APP - Medium integrity")
        };
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            title,
            WS_OVERLAPPEDWINDOW,
            100,
            100,
            800,
            500,
            if high { Some(state.owner) } else { None },
            None,
            Some(instance),
            Some((&mut *state as *mut State).cast()),
        )?;
        state.hwnd = hwnd;
        let label = if a.medium_child {
            w!("Comparison window (Medium integrity). Type here and click Commit.")
        } else if high {
            w!(
                "Administrator window (High integrity).\nType here and click Commit; close to return to the ordinary APP."
            )
        } else {
            w!(
                "Ordinary APP (Medium integrity).\nOpen its separate administrator window to test capture and input."
            )
        };
        state.label = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            label,
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            0,
            0,
            Some(hwnd),
            None,
            Some(instance),
            None,
        )?;
        state.edit = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WINDOW_STYLE(ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32),
            0,
            0,
            0,
            0,
            Some(hwnd),
            Some(HMENU(101usize as *mut _)),
            Some(instance),
            None,
        )?;
        state.button = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            if high {
                w!("Commit")
            } else {
                w!("Open administrator window")
            },
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            0,
            0,
            0,
            0,
            Some(hwnd),
            Some(HMENU(102usize as *mut _)),
            Some(instance),
            None,
        )?;
        layout(&mut state);
        // Consume the launcher's STARTF_USESHOWWINDOW before explicit actions.
        let _ = ShowWindow(hwnd, SW_HIDE);
        let stop = Arc::new(privileged_input::Handle(CreateEventW(
            None, true, false, None,
        )?));
        let worker = if high {
            let mut pid = 0;
            GetWindowThreadProcessId(state.owner, Some(&mut pid));
            let root = Arc::new(privileged_input::process(pid)?);
            let stop = stop.clone();
            let h = hwnd.0 as usize;
            Some(std::thread::spawn(move || {
                loop {
                    let reason =
                        WaitForMultipleObjects(&[stop.0, root.0, event.0], false, INFINITE);
                    if reason.0 == WAIT_OBJECT_0.0 + 2 {
                        let _ = PostMessageW(Some(HWND(h as *mut _)), OPEN, WPARAM(0), LPARAM(0));
                    } else {
                        let _ = PostMessageW(Some(HWND(h as *mut _)), EXIT, WPARAM(0), LPARAM(0));
                        break;
                    }
                }
            }))
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
            None
        };
        publish(&mut state)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN
                && msg.wParam.0 == 0x41
                && GetKeyState(VK_CONTROL.0 as i32) < 0
                && GetFocus() == state.edit
            {
                SendMessageW(state.edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        SetEvent(stop.0)?;
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        if !state.font.0.is_null() {
            let _ = DeleteObject(state.font.into());
        }
        Ok(())
    }
}
fn main() {
    let a = Args::parse();
    let error = a.state_file.with_extension("error.txt");
    if let Err(e) = run(a) {
        let _ = std::fs::write(error, format!("{e:#}"));
        std::process::exit(1)
    }
}
