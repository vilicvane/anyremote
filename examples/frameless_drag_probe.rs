//! Bounded, VM-only native drag experiment. No frame/input polling or sleeps.
#![windows_subsystem = "windows"]

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    mem::size_of,
    path::PathBuf,
    sync::{Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Caption,
    ClientSystem,
    Manual,
}
thread_local! {
    static MODE: Cell<Mode> = const { Cell::new(Mode::Caption) };
    static ANCHOR: Cell<Option<(POINT, RECT)>> = const { Cell::new(None) };
}
static TRACE: OnceLock<(Mutex<Vec<Value>>, Condvar)> = OnceLock::new();
const RESET: u32 = WM_APP + 1;

fn rect(hwnd: HWND) -> [i32; 4] {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    [r.left, r.top, r.right, r.bottom]
}
fn record(hwnd: HWND, kind: &str, value: u32) {
    let (events, changed) = TRACE.get().unwrap();
    events
        .lock()
        .unwrap()
        .push(json!({"kind":kind,"value":value,"rect":rect(hwnd)}));
    changed.notify_all();
}
fn mark() -> usize {
    TRACE.get().unwrap().0.lock().unwrap().len()
}
fn wait_event(start: usize, predicate: impl Fn(&Value) -> bool) -> Result<()> {
    let (events, changed) = TRACE.get().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut events = events.lock().unwrap();
    loop {
        if events[start..].iter().any(&predicate) {
            return Ok(());
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .context("native event deadline expired")?;
        events = changed.wait_timeout(events, left).unwrap().0;
    }
}
fn packed(x: i32, y: i32) -> LPARAM {
    LPARAM(((x as u16 as u32) | ((y as u16 as u32) << 16)) as isize)
}
fn client_point(hwnd: HWND, screen: LPARAM) -> POINT {
    let mut p = POINT {
        x: screen.0 as u16 as i16 as i32,
        y: (screen.0 >> 16) as u16 as i16 as i32,
    };
    unsafe {
        let _ = ScreenToClient(hwnd, &mut p);
    }
    p
}
fn title(p: POINT) -> bool {
    p.y >= 8 && p.y < 48 && p.x >= 8 && !(240..340).contains(&p.x)
}

unsafe extern "system" fn event_hook(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if !hwnd.0.is_null() && (event != EVENT_OBJECT_LOCATIONCHANGE || object == OBJID_WINDOW.0) {
        record(hwnd, "winevent", event);
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match message {
            RESET => {
                MODE.set(match wp.0 {
                    1 => Mode::ClientSystem,
                    2 => Mode::Manual,
                    _ => Mode::Caption,
                });
                ANCHOR.set(None);
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), 100, 100, 640, 360, SWP_SHOWWINDOW);
                let _ = SetForegroundWindow(hwnd);
                record(hwnd, "reset", wp.0 as u32);
                return LRESULT(0);
            }
            WM_NCCALCSIZE => return LRESULT(0),
            WM_NCHITTEST => {
                let p = client_point(hwnd, lp);
                let r = rect(hwnd);
                let hit = if p.x >= r[2] - r[0] - 8 && p.y >= r[3] - r[1] - 8 {
                    HTBOTTOMRIGHT
                } else if MODE.get() == Mode::Caption && title(p) {
                    HTCAPTION
                } else {
                    HTCLIENT
                };
                return LRESULT(hit as isize);
            }
            WM_NCLBUTTONDOWN => record(hwnd, "nc_down", wp.0 as u32),
            WM_LBUTTONDOWN => {
                record(hwnd, "client_down", 0);
                let p = POINT {
                    x: lp.0 as u16 as i16 as i32,
                    y: (lp.0 >> 16) as u16 as i16 as i32,
                };
                if title(p) {
                    if MODE.get() == Mode::ClientSystem {
                        let mut screen = p;
                        let _ = ClientToScreen(hwnd, &mut screen);
                        SendMessageW(
                            hwnd,
                            WM_NCLBUTTONDOWN,
                            Some(WPARAM(HTCAPTION as usize)),
                            Some(packed(screen.x, screen.y)),
                        );
                    } else if MODE.get() == Mode::Manual {
                        let mut cursor = POINT::default();
                        let mut r = RECT::default();
                        let _ = GetCursorPos(&mut cursor);
                        let _ = GetWindowRect(hwnd, &mut r);
                        ANCHOR.set(Some((cursor, r)));
                        SetCapture(hwnd);
                    }
                }
                record(hwnd, "down_complete", 0);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                if let Some((origin, r)) = ANCHOR.get() {
                    let mut cursor = POINT::default();
                    let _ = GetCursorPos(&mut cursor);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left + cursor.x - origin.x,
                        r.top + cursor.y - origin.y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            WM_LBUTTONUP => {
                ANCHOR.set(None);
                let _ = ReleaseCapture();
                record(hwnd, "up", 0);
                return LRESULT(0);
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                ANCHOR.set(None);
            }
            WM_ENTERSIZEMOVE => record(hwnd, "enter", 0),
            WM_EXITSIZEMOVE => record(hwnd, "exit", 0),
            WM_WINDOWPOSCHANGED => record(hwnd, "position", 0),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                FillRect(dc, &client, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                let text: Vec<u16> = "AnyRemote frameless drag experiment (VM only)"
                    .encode_utf16()
                    .collect();
                let _ = TextOutW(dc, 12, 70, &text);
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wp, lp)
    }
}

fn mouse(point: Option<POINT>, flags: MOUSE_EVENT_FLAGS) -> Result<()> {
    let mut mi = MOUSEINPUT {
        dwFlags: flags,
        ..Default::default()
    };
    if let Some(p) = point {
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            ensure!(
                p.x >= x && p.x < x + w && p.y >= y && p.y < y + h,
                "experiment cursor exceeds display"
            );
            mi.dx = (((p.x - x) as i64 * 65536 + 32768) / w as i64) as i32;
            mi.dy = (((p.y - y) as i64 * 65536 + 32768) / h as i64) as i32;
        }
        mi.dwFlags |= MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    }
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    };
    ensure!(
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1,
        "SendInput failed"
    );
    Ok(())
}
struct OwnedPress(bool);
impl OwnedPress {
    fn up(&mut self) -> Result<()> {
        if self.0 {
            mouse(None, MOUSEEVENTF_LEFTUP)?;
            self.0 = false;
        }
        Ok(())
    }
}
impl Drop for OwnedPress {
    fn drop(&mut self) {
        let _ = self.up();
    }
}
fn gui(hwnd: HWND) -> Result<Value> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, None), &mut info)?;
    }
    Ok(
        json!({"flags":info.flags.0,"in_move_size":info.flags.contains(GUI_INMOVESIZE),"capture":info.hwndCapture.0 as usize,"move_size":info.hwndMoveSize.0 as usize}),
    )
}
fn hit(hwnd: HWND, p: POINT) -> Result<isize> {
    let mut answer = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            packed(p.x, p.y),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            500,
            Some(&mut answer),
        )
    };
    ensure!(ok.0 != 0, "hit-test timed out");
    Ok(answer as isize)
}
fn exercise(hwnd: HWND) -> Result<Value> {
    let mut cases = Vec::new();
    for (mode, mapping, action) in [
        (0, "anchored", "move"),
        (0, "following_origin", "move"),
        (1, "anchored", "move"),
        (2, "anchored", "move"),
        (2, "following_origin", "move"),
        (0, "anchored", "stationary"),
        (0, "anchored", "escape"),
        (0, "anchored", "resize"),
        (0, "anchored", "excluded"),
        (1, "anchored", "excluded"),
        (2, "anchored", "excluded"),
    ] {
        let start = mark();
        unsafe {
            PostMessageW(Some(hwnd), RESET, WPARAM(mode), LPARAM(0))?;
        }
        wait_event(start, |e| e["kind"] == "reset")?;
        ensure!(
            unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0,
            "left button already held"
        );
        let before = rect(hwnd);
        if unsafe { GetForegroundWindow() } != hwnd {
            // Scheduled tasks cannot always request foreground. An explicit
            // click in this fixture's body performs normal Windows activation.
            let point = POINT {
                x: before[0] + 80,
                y: before[1] + 90,
            };
            ensure!(
                unsafe { WindowFromPoint(point) } == hwnd,
                "fixture activation point obscured"
            );
            let activation = mark();
            mouse(Some(point), MOUSEEVENTF_LEFTDOWN)?;
            OwnedPress(true).up()?;
            wait_event(activation, |e| e["kind"] == "up")?;
        }
        ensure!(
            unsafe { GetForegroundWindow() } == hwnd,
            "fixture did not gain foreground"
        );
        let mut base = POINT {
            x: before[0] + 80,
            y: before[1] + 24,
        };
        if action == "resize" {
            base = POINT {
                x: before[2] - 3,
                y: before[3] - 3,
            };
        }
        if action == "excluded" {
            base.x = before[0] + 280;
        }
        let hit_test = hit(hwnd, base)?;
        let excluded_hit = hit(
            hwnd,
            POINT {
                x: before[0] + 280,
                y: before[1] + 24,
            },
        )?;
        let resize_hit = hit(
            hwnd,
            POINT {
                x: before[2] - 3,
                y: before[3] - 3,
            },
        )?;
        let down_mark = mark();
        mouse(Some(base), MOUSEEVENTF_LEFTDOWN)?;
        let mut owned = OwnedPress(true);
        wait_event(down_mark, |e| {
            e["kind"]
                == if mode == 2 || action == "excluded" {
                    "down_complete"
                } else {
                    "enter"
                }
        })?;
        let during = gui(hwnd)?;
        let mut steps = Vec::new();
        let deltas: &[i32] = if matches!(action, "stationary" | "excluded") {
            &[]
        } else {
            &[20, 40, 60]
        };
        for &delta in deltas {
            let previous = rect(hwnd);
            let p = POINT {
                x: if mapping == "following_origin" {
                    previous[0] + 80 + delta
                } else {
                    base.x + delta
                },
                y: base.y,
            };
            let checkpoint = mark();
            mouse(Some(p), MOUSE_EVENT_FLAGS(0))?;
            wait_event(checkpoint, |e| {
                e["kind"] == "position" && e["rect"] != json!(previous)
            })?;
            steps.push(
                json!({"requested_delta":delta,"screen_cursor":[p.x,p.y],"window":rect(hwnd)}),
            );
        }
        let before_release = rect(hwnd);
        let up_mark = mark();
        if action == "escape" {
            ensure!(
                unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } >= 0,
                "Escape already held"
            );
            let inputs = [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_ESCAPE,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            });
            let count = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
            if count == 1 {
                unsafe {
                    SendInput(&inputs[1..], size_of::<INPUT>() as i32);
                }
            }
            ensure!(count == 2, "Escape injection incomplete");
        }
        owned.up()?;
        wait_event(up_mark, |e| {
            e["kind"]
                == if mode == 2 || action == "excluded" {
                    "up"
                } else {
                    "exit"
                }
        })?;
        if mode != 2 && action != "excluded" {
            wait_event(up_mark, |e| {
                e["kind"] == "winevent" && e["value"] == EVENT_SYSTEM_MOVESIZEEND
            })?;
        }
        let after = rect(hwnd);
        // A synchronous message provides a UI barrier before reading end state.
        hit(
            hwnd,
            POINT {
                x: after[0] + 280,
                y: after[1] + 24,
            },
        )?;
        let ended = gui(hwnd)?;
        let expected_shift = if mapping == "following_origin" {
            120
        } else {
            60
        };
        let expected = match action {
            "stationary" | "escape" | "excluded" => before,
            "resize" => [before[0], before[1], before[2] + 60, before[3]],
            _ => [
                before[0] + expected_shift,
                before[1],
                before[2] + expected_shift,
                before[3],
            ],
        };
        let passed = after == expected && ended["in_move_size"] == false && ended["capture"] == 0;
        cases.push(json!({"mode":(["caption","client_system","manual"][mode]),"mapping":mapping,"action":action,"passed":passed,"expected":expected,"hit_test":hit_test,"excluded_hit":excluded_hit,"resize_hit":resize_hit,"before":before,"before_release":before_release,"after":after,"during":during,"ended":ended,"steps":steps,"trace":TRACE.get().unwrap().0.lock().unwrap()[start..].to_vec()}));
    }
    Ok(
        json!({"passed":cases.iter().all(|c|c["passed"]==true),"pid":std::process::id(),"hwnd":hwnd.0 as usize,"dpi":unsafe {GetDpiForWindow(hwnd)},"cases":cases,"injection":"real SendInput into owned lab fixture","timing":"native messages and WinEvents; only failure deadlines"}),
    )
}
fn run(args: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    ensure!(!args.out.exists(), "output already exists");
    TRACE.set((Mutex::new(Vec::new()), Condvar::new())).unwrap();
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("AnyRemoteFramelessDragProbe"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "register fixture class");
        let previous = GetForegroundWindow();
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class.lpszClassName,
            w!("AnyRemote frameless probe"),
            WS_POPUP | WS_THICKFRAME,
            100,
            100,
            640,
            360,
            None,
            None,
            Some(instance),
            None,
        )?;
        let mut hooks = Vec::new();
        for event in [
            EVENT_SYSTEM_MOVESIZESTART,
            EVENT_SYSTEM_MOVESIZEEND,
            EVENT_SYSTEM_CAPTURESTART,
            EVENT_SYSTEM_CAPTUREEND,
            EVENT_OBJECT_LOCATIONCHANGE,
        ] {
            let hook = SetWinEventHook(
                event,
                event,
                None,
                Some(event_hook),
                std::process::id(),
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            ensure!(!hook.0.is_null(), "register WinEvent");
            hooks.push(hook);
        }
        let handle = hwnd.0 as usize;
        let worker = std::thread::spawn(move || {
            let hwnd = HWND(handle as *mut _);
            let result = exercise(hwnd);
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            result
        });
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for hook in hooks {
            let _ = UnhookWinEvent(hook);
        }
        if IsWindow(Some(previous)).as_bool() {
            let _ = SetForegroundWindow(previous);
        }
        let result = worker
            .join()
            .map_err(|_| anyhow::anyhow!("exercise panicked"))?;
        let report = match &result {
            Ok(v) => v.clone(),
            Err(e) => {
                json!({"error":format!("{e:#}"),"trace":TRACE.get().unwrap().0.lock().unwrap().clone()})
            }
        };
        write_report(&args.out, &report)?;
        result?;
        ensure!(
            report["passed"] == true,
            "native drag observations differ from the expected results"
        );
    }
    Ok(())
}
fn main() {
    let args = Args::parse();
    if let Err(e) = run(&args) {
        if !args.out.exists() {
            let _ = write_report(&args.out, &json!({"error":format!("{e:#}")}));
        }
        std::process::exit(1);
    }
}

fn write_report(path: &std::path::Path, value: &Value) -> Result<()> {
    let pending = path.with_extension("pending");
    std::fs::write(&pending, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(pending, path)?;
    Ok(())
}
