//! VM-only comparison of native Shell preview pointer delivery. The bounded
//! hold/observation intervals are diagnostic controls, not product delays.
#![windows_subsystem = "windows"]
use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde_json::{Value, json};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::ScreenToClient,
    System::{
        Performance::*, RemoteDesktop::ProcessIdToSessionId, SystemInformation::GetTickCount64,
        Threading::*,
    },
    UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Mode {
    Physical,
    Noactivate,
    Posted,
}

#[derive(Parser)]
struct Args {
    #[arg(long)]
    target_window: usize,
    #[arg(long)]
    target_pid: u32,
    #[arg(long)]
    panel_window: usize,
    #[arg(long, allow_hyphen_values = true)]
    x: i32,
    #[arg(long, allow_hyphen_values = true)]
    y: i32,
    #[arg(long)]
    fixture_log: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, value_enum)]
    mode: Mode,
    #[arg(long, default_value_t = 250)]
    hold_ms: u32,
    #[arg(long, default_value_t = 750)]
    observe_ms: u32,
}

static EVENTS: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
static TARGETS: OnceLock<ObservedThreads> = OnceLock::new();

struct ObservedThreads {
    target: u32,
    panel: u32,
}

fn qpc() -> Option<i64> {
    let mut counter = 0;
    unsafe { QueryPerformanceCounter(&mut counter) }
        .ok()
        .map(|()| counter)
}

fn qpc_frequency() -> Option<i64> {
    static FREQUENCY: OnceLock<Option<i64>> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency) }
            .ok()
            .map(|()| frequency)
    })
}

fn gui_thread(thread: u32) -> Value {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    match unsafe { GetGUIThreadInfo(thread, &mut info) } {
        Ok(()) => json!({
            "thread":thread,"active":info.hwndActive.0 as usize,
            "focus":info.hwndFocus.0 as usize,"capture":info.hwndCapture.0 as usize,
            "menu_owner":info.hwndMenuOwner.0 as usize,"move_size":info.hwndMoveSize.0 as usize,
            "flags":info.flags.0
        }),
        Err(error) => json!({"thread":thread,"error":format!("{error:#}")}),
    }
}

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

fn record(mut value: Value) {
    // Callback records carry an earlier QPC captured before the GUI queries.
    value
        .as_object_mut()
        .unwrap()
        .entry("qpc")
        .or_insert_with(|| json!(qpc()));
    value["qpc_frequency"] = json!(qpc_frequency());
    let mut events = EVENTS.get().unwrap().lock().unwrap();
    if events.len() < 4096 {
        events.push(value);
    }
}

fn hwnd(raw: usize) -> HWND {
    HWND(raw as *mut _)
}

fn class(window: HWND) -> String {
    let mut buffer = [0; 256];
    let count = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..count as usize])
}

#[derive(Clone)]
struct Identity {
    window: HWND,
    pid: u32,
    thread: u32,
    class: String,
}

impl Identity {
    fn read(window: HWND) -> Result<Self> {
        ensure!(
            unsafe { IsWindow(Some(window)) }.as_bool(),
            "HWND no longer exists"
        );
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        ensure!(pid != 0 && thread != 0, "missing HWND identity");
        Ok(Self {
            window,
            pid,
            thread,
            class: class(window),
        })
    }

    fn unchanged(&self) -> Result<()> {
        let current = Self::read(self.window)?;
        ensure!(
            current.pid == self.pid && current.thread == self.thread && current.class == self.class,
            "HWND identity changed"
        );
        Ok(())
    }

    fn describe(&self) -> Value {
        json!({"hwnd":self.window.0 as usize,"pid":self.pid,"thread":self.thread,
            "class":self.class,"root":unsafe{GetAncestor(self.window,GA_ROOT)}.0 as usize,
            "style":unsafe{GetWindowLongPtrW(self.window,GWL_STYLE)},
            "ex_style":unsafe{GetWindowLongPtrW(self.window,GWL_EXSTYLE)},
            "visible":unsafe{IsWindowVisible(self.window)}.as_bool()})
    }
}

fn session(pid: u32) -> Result<u32> {
    let mut value = 0;
    unsafe { ProcessIdToSessionId(pid, &mut value) }?;
    Ok(value)
}

fn fixture_entries(path: &PathBuf) -> Result<Vec<Value>> {
    Ok(fs::read_to_string(path)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

fn drain() {
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn observe(milliseconds: u32) {
    let until = Instant::now() + Duration::from_millis(milliseconds.into());
    loop {
        drain();
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        unsafe {
            MsgWaitForMultipleObjectsEx(
                None,
                remaining.as_millis().max(1) as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
    }
}

unsafe extern "system" fn foreground_event(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    thread: u32,
    tick: u32,
) {
    // A WinEvent's HWND is the event subject, not proof of the foreground at
    // callback time. Record both; thread activation is a separate observation.
    let timestamp = now();
    let counter = qpc();
    let tick_now = unsafe { GetTickCount64() };
    let foreground_now = unsafe { GetForegroundWindow() };
    let gui = TARGETS.get().map(
        |targets| json!({"target":gui_thread(targets.target),"panel":gui_thread(targets.panel)}),
    );
    record(
        json!({"event":"foreground","timestamp_us":timestamp,"qpc":counter,"native_event":event,
        "hwnd":window.0 as usize,"identity":Identity::read(window).ok().map(|i|i.describe()),
        "object":object,"child":child,"thread":thread,"event_tick_ms":tick,
        "callback_tick_ms":tick_now,"foreground_now":foreground_now.0 as usize,
        "callback_thread":unsafe{GetCurrentThreadId()},"gui_threads":gui}),
    );
}

struct Hook(HWINEVENTHOOK);
impl Drop for Hook {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

fn write_style(window: HWND, style: isize) -> Result<()> {
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let previous = SetWindowLongPtrW(window, GWL_EXSTYLE, style);
        let error = GetLastError();
        ensure!(
            previous != 0 || error.0 == 0,
            "SetWindowLongPtr failed: {}",
            error.0
        );
    }
    Ok(())
}

struct Noactivate {
    panel: Identity,
    owned_bit: bool,
    restored: bool,
}

impl Noactivate {
    fn apply(panel: Identity) -> Result<Self> {
        panel.unchanged()?;
        let original = unsafe { GetWindowLongPtrW(panel.window, GWL_EXSTYLE) };
        let bit = WS_EX_NOACTIVATE.0 as isize;
        let owned_bit = original & bit == 0;
        let mut guard = Self {
            panel,
            owned_bit,
            restored: false,
        };
        if owned_bit {
            write_style(guard.panel.window, original | bit)?;
        }
        guard.panel.unchanged()?;
        ensure!(
            unsafe { GetWindowLongPtrW(guard.panel.window, GWL_EXSTYLE) } & bit != 0,
            "NOACTIVATE was not set"
        );
        record(
            json!({"event":"style_applied","timestamp_us":now(),"owned_bit":owned_bit,
            "panel":guard.panel.describe()}),
        );
        // Keep the guard active until pointer release and observation finish.
        guard.restored = false;
        Ok(guard)
    }

    fn restore(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.panel.unchanged()?;
        if self.owned_bit {
            let current = unsafe { GetWindowLongPtrW(self.panel.window, GWL_EXSTYLE) };
            write_style(self.panel.window, current & !(WS_EX_NOACTIVATE.0 as isize))?;
            ensure!(
                unsafe { GetWindowLongPtrW(self.panel.window, GWL_EXSTYLE) }
                    & WS_EX_NOACTIVATE.0 as isize
                    == 0,
                "NOACTIVATE restoration not confirmed"
            );
        }
        self.restored = true;
        record(
            json!({"event":"style_restored","timestamp_us":now(),"panel":self.panel.describe()}),
        );
        Ok(())
    }
}

impl Drop for Noactivate {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            record(
                json!({"event":"style_restore_error","timestamp_us":now(),"error":format!("{error:#}")}),
            );
        }
    }
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32) -> Result<()> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let accepted = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    ensure!(accepted == 1, "SendInput accepted {accepted}/1");
    Ok(())
}

struct Release {
    posted: Option<(Identity, LPARAM)>,
    armed: bool,
}

impl Release {
    fn release(&mut self) -> Result<()> {
        if !self.armed {
            return Ok(());
        }
        if let Some((target, position)) = &self.posted {
            target.unchanged()?;
            unsafe { PostMessageW(Some(target.window), WM_LBUTTONUP, WPARAM(0), *position) }?;
        } else {
            send_mouse(MOUSEEVENTF_LEFTUP, 0, 0)?;
        }
        self.armed = false;
        record(json!({"event":"button_release_submitted","timestamp_us":now()}));
        Ok(())
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            record(
                json!({"event":"button_release_error","timestamp_us":now(),"error":format!("{error:#}")}),
            );
        }
    }
}

fn hit(panel: &Identity, point: POINT) -> Result<Identity> {
    panel.unchanged()?;
    ensure!(
        unsafe { IsWindowVisible(panel.window) }.as_bool(),
        "panel hidden"
    );
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(panel.window, &mut bounds) }?;
    ensure!(
        point.x >= bounds.left
            && point.x < bounds.right
            && point.y >= bounds.top
            && point.y < bounds.bottom,
        "point outside supplied panel"
    );
    let target = Identity::read(unsafe { WindowFromPoint(point) })?;
    ensure!(
        target.pid == panel.pid
            && (target.window == panel.window
                || unsafe { IsChild(panel.window, target.window) }.as_bool()),
        "native hit is outside supplied panel"
    );
    Ok(target)
}

fn stage(args: &Args, name: &str, initial_count: usize) -> Result<()> {
    drain();
    let foreground = unsafe { GetForegroundWindow() };
    let entries = fixture_entries(&args.fixture_log)?;
    ensure!(
        entries.len() >= initial_count,
        "fixture log truncated during experiment"
    );
    record(json!({"event":"stage","stage":name,"timestamp_us":now(),
        "foreground":foreground.0 as usize,"target_active":foreground==hwnd(args.target_window),
        "panel":Identity::read(hwnd(args.panel_window)).ok().map(|i|i.describe()),
        "native_hit":Identity::read(unsafe{WindowFromPoint(POINT{x:args.x,y:args.y})}).ok().map(|i|i.describe()),
        "fixture_events_appended":&entries[initial_count..]}));
    Ok(())
}

fn run(args: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(
        args.hold_ms <= 1000 && args.observe_ms <= 5000,
        "diagnostic intervals exceed bounds"
    );
    let target = Identity::read(hwnd(args.target_window))?;
    ensure!(
        target.pid == args.target_pid && target.class == "AnyRemote.TabsMain",
        "wrong controlled fixture"
    );
    let current_session = session(unsafe { GetCurrentProcessId() })?;
    ensure!(
        current_session != 0 && session(target.pid)? == current_session,
        "fixture/session mismatch"
    );
    let explorer = Identity::read(unsafe { GetShellWindow() })?;
    let panel = Identity::read(hwnd(args.panel_window))?;
    ensure!(
        panel.pid == explorer.pid && session(panel.pid)? == current_session,
        "not this session's Explorer panel"
    );
    ensure!(
        matches!(
            panel.class.as_str(),
            "TaskListThumbnailWnd" | "XamlExplorerHostIslandWindow"
        ),
        "unrecognized Shell preview class {}",
        panel.class
    );
    ensure!(
        unsafe { GetAncestor(panel.window, GA_ROOT) } == panel.window,
        "panel must be top level"
    );
    ensure!(
        unsafe { GetForegroundWindow() } == target.window,
        "fixture must be active before input"
    );
    ensure!(
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
            .iter()
            .all(|key| unsafe { GetAsyncKeyState(key.0 as i32) } >= 0),
        "a physical mouse button is already held"
    );
    let point = POINT {
        x: args.x,
        y: args.y,
    };
    let native_hit = hit(&panel, point)?;
    let before = fixture_entries(&args.fixture_log)?;
    ensure!(
        TARGETS
            .set(ObservedThreads {
                target: target.thread,
                panel: panel.thread
            })
            .is_ok(),
        "observation targets already set"
    );
    let hook = Hook(unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    });
    ensure!(!hook.0.is_invalid(), "foreground hook failed");
    record(
        json!({"event":"validated","timestamp_us":now(),"session":current_session,
        "target":target.describe(),"panel":panel.describe(),"native_hit":native_hit.describe(),
        "thread_dpi_context":unsafe{GetThreadDpiAwarenessContext()}.0 as isize}),
    );
    stage(args, "before", before.len())?;
    let mut noactivate = if args.mode == Mode::Noactivate {
        Some(Noactivate::apply(panel.clone())?)
    } else {
        None
    };
    let mut release = Release {
        posted: None,
        armed: false,
    };
    if args.mode == Mode::Posted {
        let mut client = point;
        ensure!(
            unsafe { ScreenToClient(native_hit.window, &mut client) }.as_bool(),
            "ScreenToClient failed"
        );
        ensure!(
            i16::try_from(client.x).is_ok() && i16::try_from(client.y).is_ok(),
            "client coordinate overflow"
        );
        let packed = LPARAM(((client.x as u16 as u32) | ((client.y as u16 as u32) << 16)) as isize);
        release.posted = Some((native_hit.clone(), packed));
        unsafe { PostMessageW(Some(native_hit.window), WM_MOUSEMOVE, WPARAM(0), packed) }?;
        native_hit.unchanged()?;
        ensure!(
            unsafe { GetForegroundWindow() } == target.window,
            "fixture lost activation before down"
        );
        release.armed = true;
        unsafe { PostMessageW(Some(native_hit.window), WM_LBUTTONDOWN, WPARAM(1), packed) }?;
    } else {
        let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        ensure!(
            width > 1
                && height > 1
                && point.x >= left
                && point.x < left + width
                && point.y >= top
                && point.y < top + height,
            "point outside virtual screen"
        );
        let dx = (i64::from(point.x - left) * 65535 / i64::from(width - 1)) as i32;
        let dy = (i64::from(point.y - top) * 65535 / i64::from(height - 1)) as i32;
        send_mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            dx,
            dy,
        )?;
        hit(&panel, point)?;
        ensure!(
            unsafe { GetForegroundWindow() } == target.window,
            "fixture lost activation before down"
        );
        release.armed = true;
        send_mouse(MOUSEEVENTF_LEFTDOWN, 0, 0)?;
    }
    record(json!({"event":"button_down_submitted","timestamp_us":now()}));
    observe(args.hold_ms);
    stage(args, "after_down", before.len())?;
    release.release()?;
    observe(args.observe_ms);
    stage(args, "after_up", before.len())?;
    if let Some(guard) = &mut noactivate {
        guard.restore()?;
    }
    drop(hook);
    Ok(())
}

fn main() -> Result<()> {
    EVENTS.set(Mutex::new(Vec::new())).unwrap();
    let args = Args::parse();
    if let Some(parent) = args.out.parent() {
        fs::create_dir_all(parent)?;
    }
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }?;
    let result = run(&args);
    let events = EVENTS.get().unwrap().lock().unwrap().clone();
    fs::write(&args.out,serde_json::to_vec_pretty(&json!({
        "mode":format!("{:?}",args.mode),"target_window":args.target_window,"target_pid":args.target_pid,
        "panel_window":args.panel_window,"point":[args.x,args.y],"hold_ms":args.hold_ms,"observe_ms":args.observe_ms,
        "success":result.is_ok(),"error":result.as_ref().err().map(|e|format!("{e:#}")),
        "set_focus_called":false,"events":events,
        "wm_activate_observation":"stage.fixture_events_appended contains actual fixture WM_ACTIVATE logs"
    }))?).context("write diagnostic evidence")?;
    result
}
