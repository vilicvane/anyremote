//! VM-only, cross-process validation of per-window capture and input routing.
//! All successful progress is driven by WGC/WinEvent/Win32 messages, not timers.
#![windows_subsystem = "windows"]
#![allow(dead_code)]
#[path = "../src/capture.rs"]
mod capture;
#[path = "../src/host_events.rs"]
mod host_events;
#[path = "../src/remote_display.rs"]
mod remote_display;
#[path = "../src/window_activation.rs"]
mod window_activation;
#[path = "../src/window_placement.rs"]
mod window_placement;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    fs,
    mem::size_of,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{LibraryLoader::GetModuleHandleW, Threading::*},
        UI::{
            Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::ShellExecuteW,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, w},
};

const COLOR: u32 = WM_APP + 41;
const POPUP: u32 = WM_APP + 42;
const QUERY: u32 = WM_APP + 43;
const RAISE: u32 = WM_APP + 44;
const MENU: u32 = WM_APP + 45;
const DIALOG: u32 = WM_APP + 46;
const A_COLOR: u32 = 0x003050d0;
const A_UPDATED: u32 = 0x00d06030;
const A_POPUP: u32 = 0x0030a0c0;
const B_COLOR: u32 = 0x0040b040;
const P_COLOR: u32 = 0x00a040c0;
const C_COLOR: u32 = 0x0030c0e0;
const READY_LIMIT: u32 = 15_000;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    fixture: bool,
    #[arg(long)]
    foreign: bool,
    #[arg(long)]
    ready_event: Option<String>,
    /// Record native activation results before running the interaction cases.
    #[arg(long)]
    activation_study: bool,
    #[arg(long, requires = "activation_study")]
    settings_foreground: bool,
    #[arg(long, requires = "settings_foreground")]
    settings_only: bool,
    #[arg(long, requires = "baseline_pid")]
    baseline_hwnd: Option<usize>,
    #[arg(long, requires = "baseline_hwnd")]
    baseline_pid: Option<u32>,
    #[arg(long, requires = "baseline_hwnd")]
    hide_baseline: bool,
    #[arg(long, requires = "baseline_hwnd")]
    show_baseline: bool,
    #[arg(long, requires = "show_baseline")]
    maximize_baseline: bool,
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn handle(value: &Value) -> HWND {
    HWND(value.as_u64().unwrap_or(0) as usize as *mut _)
}
fn write_json(path: &Path, value: &Value) -> Result<()> {
    let tmp = path.with_extension("pending");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}
fn rect(hwnd: HWND) -> Result<RECT> {
    let mut r = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut r)?;
    }
    Ok(r)
}
fn array(r: RECT) -> [i32; 4] {
    [r.left, r.top, r.right, r.bottom]
}
fn window_info(hwnd: HWND) -> Value {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut title = [0u16; 256];
        let mut class = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut title);
        let c = GetClassNameW(hwnd, &mut class);
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
        json!({"hwnd":hwnd.0 as usize,"pid":pid,"title":String::from_utf16_lossy(&title[..n as usize]),"class":String::from_utf16_lossy(&class[..c as usize]),"rect":rect(hwnd).map(array).ok(),"exstyle":GetWindowLongW(hwnd,GWL_EXSTYLE),"cloaked":cloaked})
    }
}
fn command(hwnd: HWND, message: u32, wp: usize, lp: isize) -> Result<usize> {
    let mut result = 0;
    ensure!(
        unsafe {
            SendMessageTimeoutW(
                hwnd,
                message,
                WPARAM(wp),
                LPARAM(lp),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                2000,
                Some(&mut result),
            )
        }
        .0 != 0,
        "fixture message {message} failed"
    );
    Ok(result)
}

struct Surface {
    id: usize,
    color: u32,
    clicks: u32,
    keys: u32,
    owner: HWND,
    menu_result: isize,
    dialog_result: isize,
}
thread_local! { static WINDOWS: RefCell<Vec<HWND>> = const {RefCell::new(Vec::new())}; }
unsafe fn make_window(id: usize, owner: Option<HWND>, r: RECT, color: u32) -> Result<HWND> {
    unsafe {
        let data = Box::into_raw(Box::new(Surface {
            id,
            color,
            clicks: 0,
            keys: 0,
            owner: owner.unwrap_or_default(),
            menu_result: -1,
            dialog_result: -1,
        }));
        let name = wide(&format!("AnyRemote Multiwindow {id}"));
        let made = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("AnyRemoteMultiwindowFixture"),
            PCWSTR(name.as_ptr()),
            if owner.is_some() {
                WS_POPUP | WS_CAPTION | WS_SYSMENU
            } else {
                WS_OVERLAPPEDWINDOW
            },
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            owner,
            None,
            Some(GetModuleHandleW(None)?.into()),
            Some(data.cast()),
        );
        let hwnd = match made {
            Ok(h) => h,
            Err(e) => {
                drop(Box::from_raw(data));
                return Err(e.into());
            }
        };
        WINDOWS.with(|v| v.borrow_mut().push(hwnd));
        Ok(hwnd)
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let c = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, c.lpCreateParams as isize);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Surface;
        if data.is_null() {
            return DefWindowProcW(hwnd, message, wp, lp);
        }
        match message {
            COLOR => {
                (*data).color = wp.0 as u32;
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(1)
            }
            QUERY => LRESULT(match wp.0 {
                0 => (*data).clicks as isize,
                1 => (*data).keys as isize,
                2 => (*data).menu_result,
                3 => (*data).dialog_result,
                _ => (GetKeyState(VK_CONTROL.0 as i32) < 0) as isize,
            }),
            MENU => {
                if let Ok(menu) = CreatePopupMenu() {
                    let _ = AppendMenuW(menu, MF_STRING, 101, w!("First native menu item"));
                    let _ = AppendMenuW(menu, MF_STRING, 102, w!("Second native menu item"));
                    let r = rect(hwnd).unwrap_or_default();
                    let result = TrackPopupMenuEx(
                        menu,
                        (TPM_RETURNCMD | TPM_NONOTIFY).0,
                        r.right - 30,
                        r.top + 100,
                        hwnd,
                        None,
                    );
                    (*data).menu_result = result.0 as isize;
                    let _ = DestroyMenu(menu);
                    NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, hwnd, OBJID_CLIENT.0, 0);
                }
                LRESULT(0)
            }
            DIALOG => {
                (*data).dialog_result = MessageBoxW(
                    Some(hwnd),
                    w!("Native modal dialog capture and input"),
                    w!("AnyRemote native modal probe"),
                    MB_OKCANCEL,
                )
                .0 as isize;
                NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, hwnd, OBJID_CLIENT.0, 0);
                LRESULT(0)
            }
            RAISE => {
                // A denied activation request can affect stacking. Match the
                // host path: request focus first, then raise without activation.
                let activated = wp.0 != 2 && SetForegroundWindow(hwnd).as_bool();
                let raised = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
                )
                .is_ok();
                LRESULT(activated as isize | ((raised as isize) << 1))
            }
            POPUP => {
                let r = rect(hwnd).unwrap_or_default();
                match make_window(
                    3,
                    Some(hwnd),
                    RECT {
                        left: r.right - 100,
                        top: r.top + 90,
                        right: r.right + 160,
                        bottom: r.top + 310,
                    },
                    P_COLOR,
                ) {
                    Ok(p) => {
                        if wp.0 != 0 {
                            let _ = EnableWindow(hwnd, false);
                        }
                        let _ = ShowWindow(p, SW_SHOW);
                        let _ = SetForegroundWindow(p);
                        LRESULT(p.0 as isize)
                    }
                    Err(_) => LRESULT(0),
                }
            }
            WM_LBUTTONUP => {
                (*data).clicks += 1;
                NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, hwnd, OBJID_CLIENT.0, 0);
                LRESULT(0)
            }
            WM_KEYUP if wp.0 == VK_F24.0 as usize => {
                (*data).keys += 1;
                NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, hwnd, OBJID_CLIENT.0, 0);
                LRESULT(0)
            }
            WM_KEYDOWN | WM_KEYUP if wp.0 == VK_CONTROL.0 as usize => {
                NotifyWinEvent(EVENT_OBJECT_VALUECHANGE, hwnd, OBJID_CLIENT.0, 0);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let brush = CreateSolidBrush(COLORREF((*data).color));
                FillRect(dc, &r, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_DESTROY => {
                if !(*data).owner.0.is_null() {
                    let _ = EnableWindow((*data).owner, true);
                }
                if (*data).id == 1 || (*data).id == 4 {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(data));
                DefWindowProcW(hwnd, message, wp, lp)
            }
            _ => DefWindowProcW(hwnd, message, wp, lp),
        }
    }
}
fn fixture(args: &Args) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None)?.into(),
            lpszClassName: w!("AnyRemoteMultiwindowFixture"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "register fixture class");
        let a = make_window(
            if args.foreign { 4 } else { 1 },
            None,
            RECT {
                left: 120,
                top: 100,
                right: 600,
                bottom: 460,
            },
            if args.foreign { C_COLOR } else { A_COLOR },
        )?;
        let b = if args.foreign {
            HWND::default()
        } else {
            make_window(
                2,
                None,
                RECT {
                    left: 100,
                    top: 80,
                    right: 640,
                    bottom: 500,
                },
                B_COLOR,
            )?
        };
        let _ = ShowWindow(a, SW_SHOWNOACTIVATE);
        write_json(
            &args.out,
            &json!({"pid":std::process::id(),"a":a.0 as usize,"b":b.0 as usize}),
        )?;
        let name = wide(args.ready_event.as_deref().context("missing ready event")?);
        let ready = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr()))?;
        SetEvent(ready)?;
        CloseHandle(ready)?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let windows = WINDOWS.with(|v| v.borrow().clone());
        for h in windows {
            if IsWindow(Some(h)).as_bool() {
                let _ = DestroyWindow(h);
            }
        }
    }
    Ok(())
}

struct FixtureProcess {
    child: Child,
    info: Value,
}
impl FixtureProcess {
    fn start(out: &Path, foreign: bool) -> Result<Self> {
        let tag = if foreign { "foreign" } else { "app" };
        let path = out.join(format!("{tag}-fixture.json"));
        let name = wide(&format!(
            "Local\\AnyRemoteMultiwindow-{}-{tag}",
            std::process::id()
        ));
        let ready = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr()))? };
        let name_string = String::from_utf16_lossy(&name[..name.len() - 1]);
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["--fixture", "--out"])
            .arg(&path)
            .args(["--ready-event", &name_string])
            .creation_flags(CREATE_NO_WINDOW.0);
        if foreign {
            cmd.arg("--foreign");
        }
        let mut child = cmd.spawn()?;
        let ready_result = unsafe { WaitForSingleObject(ready, READY_LIMIT) };
        unsafe {
            CloseHandle(ready)?;
        }
        if ready_result != WAIT_OBJECT_0 {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("fixture readiness deadline");
        }
        let info = serde_json::from_slice(&fs::read(path)?)?;
        Ok(Self { child, info })
    }
}
impl Drop for FixtureProcess {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(
                Some(handle(&self.info["a"])),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, self.child.id()) } {
            let result = unsafe { WaitForSingleObject(process, 3000) };
            unsafe {
                let _ = CloseHandle(process);
            }
            if result != WAIT_OBJECT_0 {
                let _ = self.child.kill();
            }
        }
        let _ = self.child.wait();
    }
}
static EVENTS: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
static SIGNAL: OnceLock<Arc<host_events::Signal>> = OnceLock::new();
unsafe extern "system" fn hook(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if !hwnd.0.is_null()
        && (object == OBJID_WINDOW.0
            || event == EVENT_SYSTEM_FOREGROUND
            || event == EVENT_OBJECT_VALUECHANGE)
    {
        EVENTS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .push(json!({"event":event,"hwnd":hwnd.0 as usize,"object":object}));
        SIGNAL.get().unwrap().notify(1);
    }
}
struct Observer {
    id: u32,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Observer {
    fn start(pid: u32) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let hook = SetWinEventHook(
                EVENT_MIN,
                EVENT_MAX,
                None,
                Some(hook),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            let _ = tx.send((GetCurrentThreadId(), !hook.0.is_null()));
            if !hook.0.is_null() {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWinEvent(hook);
            }
        });
        let (id, ok) = rx.recv()?;
        ensure!(ok, "WinEvent subscription failed");
        Ok(Self {
            id,
            worker: Some(worker),
        })
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.worker.take() {
            let _ = t.join();
        }
    }
}
fn wait_until(mut predicate: impl FnMut() -> Result<bool>, label: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if predicate()? {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "event deadline: {label}");
        SIGNAL.get().unwrap().wait(Some(deadline));
    }
}
fn snapshot(pid: u32) -> Result<Value> {
    unsafe extern "system" fn enumerate(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let (pid, items) = &mut *(lp.0 as *mut (u32, Vec<Value>));
            let mut actual = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut actual));
            if (actual == *pid || (*pid == 0 && IsWindowVisible(hwnd).as_bool()))
                && let Ok(r) = rect(hwnd)
            {
                items.push(json!({"hwnd":hwnd.0 as usize,"pid":actual,"owner":GetWindow(hwnd,GW_OWNER).unwrap_or_default().0 as usize,"visible":IsWindowVisible(hwnd).as_bool(),"enabled":IsWindowEnabled(hwnd).as_bool(),"rect":array(r),"dpi":GetDpiForWindow(hwnd),"details":window_info(hwnd)}));
            }
            BOOL(1)
        }
    }
    let mut data = (pid, Vec::new());
    unsafe {
        EnumWindows(
            Some(enumerate),
            LPARAM((&mut data as *mut (u32, Vec<Value>)) as isize),
        )?;
    }
    Ok(
        json!({"foreground":unsafe{GetForegroundWindow()}.0 as usize,"windows_front_to_back":data.1}),
    )
}
fn point(hwnd: HWND) -> Result<POINT> {
    let mut r = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut r)?;
        let mut p = POINT {
            x: r.right / 2,
            y: r.bottom / 2,
        };
        ensure!(ClientToScreen(hwnd, &mut p).as_bool(), "client mapping");
        Ok(p)
    }
}
fn rgb(color: u32) -> [u8; 3] {
    [color as u8, (color >> 8) as u8, (color >> 16) as u8]
}
fn sample(frame: &capture::CapturedFrame, hwnd: HWND, p: POINT) -> Result<[u8; 3]> {
    let outer = rect(hwnd)?;
    let mut dwm = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut dwm as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    let r = [if ok { dwm } else { outer }, outer]
        .into_iter()
        .find(|r| r.right - r.left == frame.width as i32 && r.bottom - r.top == frame.height as i32)
        .context("WGC dimensions mismatch")?;
    let (x, y) = (p.x - r.left, p.y - r.top);
    ensure!(
        x >= 0 && y >= 0 && x < frame.width as i32 && y < frame.height as i32,
        "sample outside capture"
    );
    let i = (y as usize * frame.width as usize + x as usize) * 4;
    Ok([frame.bgra[i + 2], frame.bgra[i + 1], frame.bgra[i]])
}
fn save_frame(path: &Path, frame: &capture::CapturedFrame) -> Result<()> {
    let mut rgba = frame.bgra.clone();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let mut encoder = png::Encoder::new(
        std::io::BufWriter::new(fs::File::create(path)?),
        frame.width,
        frame.height,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(())
}
fn new_capture(hwnd: HWND, secondary: bool) -> Result<capture::WindowCapture> {
    let wake = SIGNAL.get().unwrap().clone();
    capture::WindowCapture::new_event_driven_with_secondary(hwnd, secondary, false, move || {
        wake.notify(2)
    })
}
fn expect_frame(
    capture: &mut capture::WindowCapture,
    hwnd: HWND,
    p: POINT,
    color: u32,
    after: i64,
    path: &Path,
) -> Result<Value> {
    let mut matched = None;
    let mut observed = Vec::new();
    let result = wait_until(
        || {
            if let Some(f) = capture.try_latest_frame()? {
                let actual = sample(&f, hwnd, p)?;
                observed.push(json!({"rgb":actual,"timestamp_100ns":f.timestamp_100ns}));
                if actual == rgb(color) && f.timestamp_100ns > after {
                    matched = Some(f);
                    return Ok(true);
                }
            }
            Ok(false)
        },
        "fresh expected WGC pixels",
    );
    match matched {
        Some(f) => {
            save_frame(path, &f)?;
            Ok(
                json!({"passed":true,"rgb":rgb(color),"width":f.width,"height":f.height,"timestamp_100ns":f.timestamp_100ns,"file":path.file_name().unwrap().to_string_lossy(),"observed":observed}),
            )
        }
        None => Ok(
            json!({"passed":false,"error":format!("{:#}",result.unwrap_err()),"observed":observed,"expected":rgb(color)}),
        ),
    }
}
fn mouse(p: Option<POINT>, flags: MOUSE_EVENT_FLAGS) -> Result<()> {
    let mut mi = MOUSEINPUT {
        dwFlags: flags,
        ..Default::default()
    };
    if let Some(p) = p {
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            ensure!(
                p.x >= x && p.y >= y && p.x < x + w && p.y < y + h,
                "pointer exceeds guest desktop"
            );
            mi.dx = (((p.x - x) as i64 * 65536 + 32768) / w as i64) as i32;
            mi.dy = (((p.y - y) as i64 * 65536 + 32768) / h as i64) as i32;
            mi.dwFlags |= MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE;
        }
    }
    ensure!(
        unsafe {
            SendInput(
                &[INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 { mi },
                }],
                size_of::<INPUT>() as i32,
            )
        } == 1,
        "guest pointer injection failed"
    );
    Ok(())
}
struct Press(bool);
impl Drop for Press {
    fn drop(&mut self) {
        if self.0 {
            let _ = mouse(None, MOUSEEVENTF_LEFTUP);
        }
    }
}
fn click(hwnd: HWND) -> Result<Value> {
    ensure!(
        unsafe { IsWindowEnabled(hwnd) }.as_bool(),
        "disabled target must redirect to its modal popup"
    );
    let p = point(hwnd)?;
    raise_for_point(hwnd, p)?;
    wait_until(
        || Ok(unsafe { WindowFromPoint(p) } == hwnd),
        "requested window becomes hit-test target",
    )?;
    let before = command(hwnd, QUERY, 0, 0)?;
    mouse(Some(p), MOUSEEVENTF_LEFTDOWN)?;
    let mut held = Press(true);
    mouse(None, MOUSEEVENTF_LEFTUP)?;
    held.0 = false;
    wait_until(
        || Ok(command(hwnd, QUERY, 0, 0)? > before),
        "APP acknowledges click",
    )?;
    ensure!(
        unsafe { GetForegroundWindow() } == hwnd,
        "clicked APP did not acquire foreground"
    );
    Ok(
        json!({"target":hwnd.0 as usize,"before":before,"after":command(hwnd,QUERY,0,0)?,"foreground":unsafe{GetForegroundWindow()}.0 as usize,"passed":true}),
    )
}
fn raise_for_point(hwnd: HWND, p: POINT) -> Result<Value> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let result = window_activation::for_click(hwnd, pid, p)?;
        Ok(
            json!({"activation_return":result.foreground_requested,"topmost_roundtrip":result.topmost_roundtrip,"hit":window_info(WindowFromPoint(p)),"target":window_info(hwnd)}),
        )
    }
}
fn find_class(pid: u32, class: &str) -> Result<Option<HWND>> {
    Ok(snapshot(pid)?["windows_front_to_back"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["visible"] == true && w["details"]["class"] == class)
        .map(|w| handle(&w["hwnd"])))
}
fn escape_foreground_owned(pid: u32) -> Result<()> {
    unsafe {
        let mut actual = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut actual));
        ensure!(
            actual == pid,
            "refuse Escape to unrelated foreground process"
        );
        let input = [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        });
        ensure!(
            GetAsyncKeyState(VK_ESCAPE.0 as i32) >= 0,
            "Escape already held"
        );
        let n = SendInput(&input, size_of::<INPUT>() as i32);
        if n == 1 {
            SendInput(&input[1..], size_of::<INPUT>() as i32);
        }
        ensure!(n == 2, "Escape injection failed");
    }
    Ok(())
}
struct ControlPress;
impl ControlPress {
    fn down() -> Result<Self> {
        ensure!(
            unsafe { GetAsyncKeyState(VK_LCONTROL.0 as i32) } >= 0,
            "Ctrl already held"
        );
        Self::send(KEYBD_EVENT_FLAGS(0))?;
        Ok(Self)
    }
    fn send(flags: KEYBD_EVENT_FLAGS) -> Result<()> {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_LCONTROL,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        ensure!(
            unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1,
            "Ctrl transition failed"
        );
        Ok(())
    }
}
impl Drop for ControlPress {
    fn drop(&mut self) {
        let _ = Self::send(KEYEVENTF_KEYUP);
    }
}
fn first_frame(cap: &mut capture::WindowCapture, path: &Path) -> Result<Value> {
    let mut frame = None;
    let mut rejected = 0;
    wait_until(
        || {
            if let Some(f) = cap.try_latest_frame()? {
                let top = if f.height > 80 { 40 } else { 0 };
                let pixels = &f.bgra[top * f.width as usize * 4..];
                let painted = pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|p| p[3] > 0 && p[..3].iter().any(|v| *v > 16))
                    .count();
                if painted > pixels.len() / 4 / 10 {
                    frame = Some(f);
                    return Ok(true);
                }
                rejected += 1;
            }
            Ok(false)
        },
        "native popup painted pixels",
    )?;
    let f = frame.unwrap();
    save_frame(path, &f)?;
    Ok(
        json!({"width":f.width,"height":f.height,"timestamp_100ns":f.timestamp_100ns,"rejected_unpainted_frames":rejected,"file":path.file_name().unwrap().to_string_lossy()}),
    )
}
fn keyboard(hwnd: HWND) -> Result<Value> {
    ensure!(
        unsafe { GetForegroundWindow() } == hwnd,
        "wrong keyboard target"
    );
    ensure!(
        unsafe { GetAsyncKeyState(VK_F24.0 as i32) } >= 0,
        "F24 already down"
    );
    let before = command(hwnd, QUERY, 1, 0)?;
    let inputs = [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP].map(|dw_flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_F24,
                dwFlags: dw_flags,
                ..Default::default()
            },
        },
    });
    let n = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if n == 1 {
        unsafe {
            SendInput(&inputs[1..], size_of::<INPUT>() as i32);
        }
    }
    ensure!(n == 2, "keyboard injection incomplete");
    wait_until(
        || Ok(command(hwnd, QUERY, 1, 0)? > before),
        "APP acknowledges F24",
    )?;
    Ok(
        json!({"target":hwnd.0 as usize,"before":before,"after":command(hwnd,QUERY,1,0)?,"passed":true}),
    )
}
fn run_activation_study(out: &Path, settings: bool, only_settings: bool) -> Result<Value> {
    fs::create_dir_all(out)?;
    let _ = EVENTS.set(Mutex::new(Vec::new()));
    let _ = SIGNAL.set(host_events::Signal::new());
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _observer = Observer::start(0)?;
    if settings {
        let launched = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("ms-settings:display"),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        ensure!(launched.0 as usize > 32, "open Settings failed");
        wait_until(
            || Ok(window_info(unsafe { GetForegroundWindow() })["title"] == "Settings"),
            "Settings foreground",
        )?;
    }
    if only_settings {
        return Ok(
            json!({"passed":true,"kind":"settings_foreground_precondition","foreground":window_info(unsafe{GetForegroundWindow()})}),
        );
    }
    let app = FixtureProcess::start(out, false)?;
    let a = handle(&app.info["a"]);
    let previous = unsafe { GetForegroundWindow() };
    let observe = || -> Result<Value> {
        unsafe {
            // A compositor barrier is a diagnostic observation boundary, not
            // an arbitrary delay or an input/production scheduling mechanism.
            let _ = DwmFlush();
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let _ = GetGUIThreadInfo(0, &mut gui);
            Ok(
                json!({"foreground":window_info(GetForegroundWindow()),"target":window_info(a),"hit":window_info(WindowFromPoint(point(a)?)),"gui_flags":gui.flags.0,"menu_owner":gui.hwndMenuOwner.0 as usize}),
            )
        }
    };
    let mut observations = vec![json!({"step":"initial","state":observe()?})];
    let result = command(a, RAISE, 0, 0)?;
    observations.push(json!({"step":"fixture_activation_then_raise","foreground_return":result&1!=0,"raise_return":result&2!=0,"state":observe()?}));
    unsafe {
        let foreground_result = SetForegroundWindow(a).as_bool();
        let raise_result = SetWindowPos(
            a,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        observations.push(json!({"step":"controller_activation_then_raise","foreground_return":foreground_result,"raise_result":format!("{raise_result:?}"),"state":observe()?}));
        let raise_result = SetWindowPos(
            a,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        observations.push(json!({"step":"diagnostic_temporary_topmost","raise_result":format!("{raise_result:?}"),"state":observe()?}));
        SetWindowPos(
            a,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )?;
        observations.push(json!({"step":"normal_before_click","state":observe()?}));
        let can_click = WindowFromPoint(point(a)?) == a;
        let clicked = if can_click { Some(click(a)?) } else { None };
        SetWindowPos(
            a,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )?;
        observations
            .push(json!({"step":"restore_normal_zorder","click":clicked,"state":observe()?}));
    }
    // Do not synthesize input to Settings or any other unrelated APP.
    let result = json!({"passed":true,"kind":"activation_observations_not_compatibility_pass","controller_pid":std::process::id(),"initial_foreground":window_info(previous),"observations":observations,"snapshot":snapshot(0)?});
    Ok(result)
}
fn run_dpi_cycle(
    out: &Path,
    hwnd: HWND,
    pid: u32,
    hide: bool,
    show: bool,
    maximize: bool,
) -> Result<Value> {
    fs::create_dir_all(out)?;
    let _ = EVENTS.set(Mutex::new(Vec::new()));
    let _ = SIGNAL.set(host_events::Signal::new());
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let _observer = Observer::start(pid)?;
    let before = window_placement::geometry(hwnd, pid)?;
    if show {
        unsafe {
            let _ = ShowWindow(hwnd, if maximize { SW_MAXIMIZE } else { SW_SHOWNORMAL });
        }
        return Ok(
            json!({"passed":true,"kind":"show_baseline_dpi_diagnostic","before":before,"after":window_placement::geometry(hwnd,pid)?}),
        );
    }
    let mut steps = vec![];
    for dpi in [144, 192, 120, 144] {
        let scale = remote_display::request_dpi(dpi)?;
        wait_until(
            || Ok(unsafe { GetDpiForWindow(hwnd) } == dpi),
            "APP actual DPI changes",
        )?;
        steps.push(json!({"requested_dpi":dpi,"scale":scale,"app":window_placement::geometry(hwnd,pid)?,"monitors":window_placement::monitors()?}));
    }
    if hide {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    Ok(
        json!({"passed":true,"kind":"remote_idd_dpi_cycle","before":before,"steps":steps,"final_dpi":144,"hidden_at_disconnect":hide,"restoration":"caller must return session to console and verify original DPI and geometry"}),
    )
}
fn run_probe(out: &Path, cases: &mut Vec<Value>) -> Result<Value> {
    fs::create_dir_all(out)?;
    let _ = EVENTS.set(Mutex::new(Vec::new()));
    let _ = SIGNAL.set(host_events::Signal::new());
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let app = FixtureProcess::start(out, false)?;
    let a = handle(&app.info["a"]);
    let b = handle(&app.info["b"]);
    let observer = Observer::start(app.child.id())?;
    let mut ca = new_capture(a, false)?;
    let first = expect_frame(
        &mut ca,
        a,
        point(a)?,
        A_COLOR,
        0,
        &out.join("a-initial.png"),
    )?;
    let first_time = first["timestamp_100ns"].as_i64().unwrap_or(0);
    cases
        .push(json!({"name":"initial_independent_capture","passed":first["passed"],"frame":first}));
    raise_for_point(b, point(a)?)?;
    wait_until(
        || Ok(unsafe { WindowFromPoint(point(a)?) } == b),
        "B completely covers A",
    )
    .with_context(|| {
        format!(
            "A={} B={} hit={} foreground={} screen={:?} point={:?} snapshot={:?}",
            a.0 as usize,
            b.0 as usize,
            window_info(unsafe { WindowFromPoint(point(a).unwrap_or_default()) }),
            window_info(unsafe { GetForegroundWindow() }),
            unsafe {
                [
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                ]
            },
            point(a),
            snapshot(0)
        )
    })?;
    let a_bounds = rect(a)?;
    let b_bounds = rect(b)?;
    ensure!(
        b_bounds.left <= a_bounds.left
            && b_bounds.top <= a_bounds.top
            && b_bounds.right >= a_bounds.right
            && b_bounds.bottom >= a_bounds.bottom,
        "A is not completely covered"
    );
    let mut cb = new_capture(b, false)?;
    command(a, COLOR, A_UPDATED as usize, 0)?;
    let hidden = expect_frame(
        &mut ca,
        a,
        point(a)?,
        A_UPDATED,
        first_time,
        &out.join("a-updated-under-b.png"),
    )?;
    let covering = expect_frame(
        &mut cb,
        b,
        point(b)?,
        B_COLOR,
        0,
        &out.join("b-visible.png"),
    )?;
    cases.push(json!({"name":"fully_occluded_window_updates","passed":hidden["passed"]==true&&covering["passed"]==true,"a_frame":hidden,"b_frame":covering,"snapshot":snapshot(app.child.id())?}));
    let input_a = click(a)?;
    let key_a = keyboard(a)?;
    let input_b = click(b)?;
    let key_b = keyboard(b)?;
    cases.push(json!({"name":"independent_window_activation_and_input","passed":command(a,QUERY,0,0)?==1&&command(b,QUERY,0,0)?==1&&command(a,QUERY,1,0)?==1&&command(b,QUERY,1,0)?==1,"a_click":input_a,"a_key":key_a,"b_click":input_b,"b_key":key_b,"snapshot":snapshot(app.child.id())?}));
    let foreign = FixtureProcess::start(out, true)?;
    let c = handle(&foreign.info["a"]);
    raise_for_point(c, point(a)?)?;
    let foreign_hit = unsafe { WindowFromPoint(point(a)?) };
    let group = snapshot(app.child.id())?;
    let rejected = foreign_hit == c
        && !group["windows_front_to_back"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["hwnd"] == c.0 as usize);
    let restored = click(a)?;
    cases.push(json!({"name":"foreign_occluder_excluded_and_no_click_leak","passed":rejected&&command(c,QUERY,0,0)?==0,"hit_before":foreign_hit.0 as usize,"excluded_pid":foreign.child.id(),"group":group,"activation":restored}));
    drop(foreign);
    let p = HWND(command(a, POPUP, 1, 0)? as *mut _);
    ensure!(!p.0.is_null(), "popup creation failed");
    wait_until(
        || Ok(unsafe { IsWindowVisible(p) }.as_bool()),
        "popup visibility",
    )?;
    let popup_bounds = rect(p)?;
    let popup_wake = host_events::MessageWake::new()?;
    let native_wake = popup_wake.clone();
    let frame_wake = SIGNAL.get().unwrap().clone();
    let mut cp = capture::WindowCapture::new_event_driven(p, false, move || {
        native_wake.notify();
        frame_wake.notify(2);
    })?;
    let popup_frame = expect_frame(
        &mut cp,
        p,
        point(p)?,
        P_COLOR,
        0,
        &out.join("popup-independent.png"),
    )?;
    let group = snapshot(app.child.id())?;
    let owner = unsafe { GetWindow(p, GW_OWNER) }?;
    let modal = unsafe {
        !IsWindowEnabled(a).as_bool() && IsWindowEnabled(p).as_bool() && GetLastActivePopup(a) == p
    };
    let overlap = POINT {
        x: a_bounds.right - 60,
        y: popup_bounds.top + 70,
    };
    command(a, COLOR, A_POPUP as usize, 0)?;
    let independent_main = expect_frame(
        &mut ca,
        a,
        overlap,
        A_POPUP,
        hidden["timestamp_100ns"].as_i64().unwrap_or(0),
        &out.join("main-independent-with-popup.png"),
    )?;
    cases.push(json!({"name":"owned_popup_outside_main_captured_separately","passed":popup_frame["passed"]==true&&independent_main["passed"]==true&&owner==a&&popup_bounds.right>a_bounds.right&&modal,"popup_frame":popup_frame,"main_frame":independent_main,"snapshot":group,"popup_outside_main_pixels":popup_bounds.right-a_bounds.right}));
    let mut combined = new_capture(a, true)?;
    let merged = expect_frame(
        &mut combined,
        a,
        overlap,
        P_COLOR,
        0,
        &out.join("main-secondary-clipped.png"),
    )?;
    cases.push(json!({"name":"secondary_composition_stays_within_main_bounds","passed":merged["passed"]==true&&merged["width"]==first["width"]&&merged["height"]==first["height"],"frame":merged,"main_bounds":array(a_bounds),"popup_bounds":array(popup_bounds)}));
    let a_clicks = command(a, QUERY, 0, 0)?;
    let a_keys = command(a, QUERY, 1, 0)?;
    let disabled_owner_rejected = click(a).is_err();
    let modal_click = click(p)?;
    let modal_key = keyboard(p)?;
    cases.push(json!({"name":"disabled_owner_routes_only_to_modal_popup","passed":disabled_owner_rejected&&!unsafe{IsWindowEnabled(a)}.as_bool()&&command(a,QUERY,0,0)?==a_clicks&&command(a,QUERY,1,0)?==a_keys,"disabled_owner_rejected":disabled_owner_rejected,"click":modal_click,"key":modal_key}));
    command(p, WM_CLOSE, 0, 0)?;
    wait_until(
        || {
            let destroyed = EVENTS
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .iter()
                .any(|e| e["event"] == EVENT_OBJECT_DESTROY && e["hwnd"] == p.0 as usize);
            Ok(destroyed && !unsafe { IsWindow(Some(p)) }.as_bool())
        },
        "popup HWND destruction and lifecycle event",
    )?;
    // HWND lifetime is authoritative. WGC Closed can lag behind DESTROY;
    // keeping an input target alive until that callback would be incorrect.
    let capture_closed_at_retirement = cp.is_closed();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !cp.is_closed() {
        popup_wake.wait_until(Some(deadline))?;
    }
    let closed_after_message_pump = cp.is_closed();
    drop(cp);
    let restored = click(a)?;
    let group = snapshot(app.child.id())?;
    cases.push(json!({"name":"popup_destroy_removes_target_and_restores_owner","passed":unsafe{IsWindowEnabled(a)}.as_bool()&&!group["windows_front_to_back"].as_array().unwrap().iter().any(|w|w["hwnd"]==p.0 as usize),"wgc_closed_at_retirement":capture_closed_at_retirement,"closed_after_message_pump":closed_after_message_pump,"retirement_source":"EVENT_OBJECT_DESTROY and invalid HWND; capture explicitly dropped","stale_hwnd_rejected":!unsafe{IsWindow(Some(p))}.as_bool(),"owner_click":restored,"snapshot":group}));
    unsafe {
        let _ = ShowWindow(b, SW_HIDE);
    }
    wait_until(|| Ok(!unsafe { IsWindowVisible(b) }.as_bool()), "hide B")?;
    let hidden_state = snapshot(app.child.id())?;
    command(b, RAISE, 0, 0)?;
    let shown_state = snapshot(app.child.id())?;
    cases.push(json!({"name":"hide_show_preserves_identity","passed":unsafe{IsWindowVisible(b)}.as_bool(),"hidden":hidden_state,"shown":shown_state}));
    let _ = click(a)?;
    unsafe {
        PostMessageW(Some(a), MENU, WPARAM(0), LPARAM(0))?;
    }
    wait_until(
        || Ok(find_class(app.child.id(), "#32768")?.is_some()),
        "native menu appears",
    )?;
    let menu = find_class(app.child.id(), "#32768")?.unwrap();
    let mut menu_cap = new_capture(menu, false)?;
    let menu_frame = first_frame(&mut menu_cap, &out.join("native-menu.png"))?;
    let menu_state = snapshot(app.child.id())?;
    escape_foreground_owned(app.child.id())?;
    wait_until(
        || Ok(command(a, QUERY, 2, 0)? == 0),
        "menu cancellation acknowledgement",
    )?;
    cases.push(json!({"name":"native_popup_menu_capture_and_escape","passed":!unsafe{IsWindow(Some(menu))}.as_bool(),"menu":window_info(menu),"frame":menu_frame,"snapshot":menu_state}));
    drop(menu_cap);
    unsafe {
        PostMessageW(Some(a), DIALOG, WPARAM(0), LPARAM(0))?;
    }
    wait_until(
        || Ok(find_class(app.child.id(), "#32770")?.is_some()),
        "native MessageBox appears",
    )?;
    let dialog = find_class(app.child.id(), "#32770")?.unwrap();
    let mut dialog_cap = new_capture(dialog, false)?;
    let dialog_frame = first_frame(&mut dialog_cap, &out.join("native-dialog.png"))?;
    let owner_disabled = !unsafe { IsWindowEnabled(a) }.as_bool();
    escape_foreground_owned(app.child.id())?;
    wait_until(
        || Ok(command(a, QUERY, 3, 0)? == IDCANCEL.0 as usize),
        "native dialog cancellation acknowledgement",
    )?;
    cases.push(json!({"name":"native_messagebox_owner_and_escape","passed":owner_disabled&&unsafe{IsWindowEnabled(a)}.as_bool()&&!unsafe{IsWindow(Some(dialog))}.as_bool(),"frame":dialog_frame,"owner_was_disabled":owner_disabled}));
    drop(dialog_cap);
    unsafe {
        let _ = ShowWindow(b, SW_MINIMIZE);
    }
    wait_until(|| Ok(unsafe { IsIconic(b) }.as_bool()), "B minimized")?;
    command(b, COLOR, A_POPUP as usize, 0)?;
    unsafe {
        let _ = ShowWindow(b, SW_RESTORE);
    }
    let recovered = expect_frame(
        &mut cb,
        b,
        point(b)?,
        A_POPUP,
        0,
        &out.join("b-restored.png"),
    )?;
    cases.push(json!({"name":"minimize_restore_recovers_fresh_capture","passed":recovered["passed"]==true&&!unsafe{IsIconic(b)}.as_bool(),"frame":recovered}));
    let owned = HWND(command(a, POPUP, 0, 0)? as *mut _);
    unsafe {
        SetWindowPos(
            owned,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )?;
    }
    let family_before = snapshot(app.child.id())?;
    window_activation::raise_preserving_topmost(a, app.child.id())?;
    let is_topmost = |h| unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 };
    cases.push(json!({"name":"activation_preserves_mixed_owner_topmost_flags","passed":!is_topmost(a)&&is_topmost(owned),"before":family_before,"after":snapshot(app.child.id())?}));
    window_activation::raise_preserving_topmost(owned, app.child.id())?;
    cases.push(json!({"name":"activation_preserves_original_topmost_target","passed":is_topmost(owned)&&!is_topmost(a)}));
    command(owned, WM_CLOSE, 0, 0)?;
    let _ = click(a)?;
    let held = ControlPress::down()?;
    wait_until(
        || Ok(command(a, QUERY, 4, 0)? == 1),
        "fixture receives Ctrl down",
    )?;
    window_activation::raise_preserving_topmost(a, app.child.id())?;
    let held_preserved =
        command(a, QUERY, 4, 0)? == 1 && unsafe { GetAsyncKeyState(VK_LCONTROL.0 as i32) } < 0;
    drop(held);
    wait_until(
        || Ok(command(a, QUERY, 4, 0)? == 0),
        "fixture receives Ctrl up",
    )?;
    cases.push(json!({"name":"activation_does_not_reset_held_modifier","passed":held_preserved&&unsafe{GetAsyncKeyState(VK_LCONTROL.0 as i32)}>=0}));
    let blocker = FixtureProcess::start(out, true)?;
    let blocked_by = handle(&blocker.info["a"]);
    unsafe {
        SetWindowPos(
            blocked_by,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )?;
    }
    let clicks_before = command(a, QUERY, 0, 0)?;
    let rejected = window_activation::for_click(a, app.child.id(), point(a)?).is_err();
    cases.push(json!({"name":"foreign_topmost_blocks_without_input_leak","passed":rejected&&command(blocked_by,QUERY,0,0)?==0&&command(a,QUERY,0,0)?==clicks_before&&!is_topmost(a),"foreign_topmost":is_topmost(blocked_by)}));
    drop(blocker);
    // Process closure drains native events before the observer is removed.
    drop(combined);
    drop(cb);
    drop(ca);
    drop(app);
    drop(observer);
    let events = EVENTS.get().unwrap().lock().unwrap().clone();
    let event_seen = |id: u32| events.iter().any(|e| e["event"] == id);
    let lifecycle_seen = [
        EVENT_OBJECT_CREATE,
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_HIDE,
        EVENT_SYSTEM_FOREGROUND,
    ]
    .into_iter()
    .all(event_seen);
    cases.push(json!({"name":"cross_process_lifecycle_events","passed":lifecycle_seen}));
    Ok(
        json!({"passed":cases.iter().all(|c|c["passed"]==true),"controller_pid":std::process::id(),"cases":cases,"events":events,"scope":"VM only; fixture, foreign fixture, and capture/controller are separate processes","scheduling":"WGC and WinEvent wakeups; only failure deadlines"}),
    )
}
fn main() {
    let args = Args::parse();
    let result = (|| -> Result<()> {
        ensure!(
            std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "dedicated VM only"
        );
        if args.fixture {
            return fixture(&args);
        }
        let mut cases = Vec::new();
        let result = if let (Some(hwnd), Some(pid)) = (args.baseline_hwnd, args.baseline_pid) {
            run_dpi_cycle(
                &args.out,
                HWND(hwnd as *mut _),
                pid,
                args.hide_baseline,
                args.show_baseline,
                args.maximize_baseline,
            )
        } else if args.activation_study {
            run_activation_study(&args.out, args.settings_foreground, args.settings_only)
        } else {
            run_probe(&args.out, &mut cases)
        };
        let report = match &result {
            Ok(v) => v.clone(),
            Err(e) => {
                json!({"error":format!("{e:#}"),"cases":cases,"events":EVENTS.get().map(|v|v.lock().unwrap().clone())})
            }
        };
        write_json(&args.out.join("report.json"), &report)?;
        result?;
        ensure!(report["passed"] == true, "multiwindow cases failed");
        Ok(())
    })();
    if result.is_err() {
        std::process::exit(1);
    }
}
