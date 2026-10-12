//! VM-only UIA diagnostic: inspect a real Shell preview, then optionally invoke
//! one exposed action without pointer injection or SetFocus. The observation
//! deadline belongs to this diagnostic; it is not a product input delay.
#![windows_subsystem = "windows"]
use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde_json::{Value, json};
use windows::Win32::{
    Foundation::*,
    System::{Com::*, Threading::*},
    UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Action {
    Inspect,
    Invoke,
    Select,
    Default,
}

#[derive(Clone, Parser)]
struct Args {
    #[arg(long)]
    target_window: usize,
    #[arg(long)]
    target_pid: u32,
    #[arg(long)]
    panel_window: usize,
    /// Existing fixture log that records WM_ACTIVATE, not a derived final state.
    #[arg(long)]
    fixture_log: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, value_enum, default_value = "inspect")]
    action: Action,
    /// RawView child-index path from this probe's inventory, e.g. 0.2.1.
    #[arg(long, requires = "expected_name")]
    element_path: Option<String>,
    #[arg(long, requires = "element_path")]
    expected_name: Option<String>,
    /// Inspect a physical point and its UIA ancestors without moving the mouse.
    #[arg(long, num_args = 2)]
    hit_test: Vec<i32>,
    /// Bounded post-action observation, to include asynchronous activation.
    #[arg(long, default_value_t = 1000)]
    observe_ms: u32,
}

static EVENTS: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();

fn timestamp_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

fn hwnd(value: usize) -> HWND {
    HWND(value as *mut _)
}

fn owner(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

fn class(window: HWND) -> String {
    let mut buffer = [0; 256];
    let count = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..count as usize])
}

fn record(value: Value) {
    let mut events = EVENTS.get().unwrap().lock().unwrap();
    if events.len() < 4096 {
        events.push(value);
    }
}

unsafe extern "system" fn foreground_event(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    thread: u32,
    event_tick_ms: u32,
) {
    record(json!({
        "event":"foreground", "timestamp_us":timestamp_us(), "event_tick_ms":event_tick_ms,
        "native_event":event, "hwnd":window.0 as usize, "pid":owner(window),
        "class":class(window), "object":object, "child":child, "thread":thread,
    }));
}

fn fixture_entries(path: &PathBuf) -> Result<Vec<Value>> {
    Ok(fs::read_to_string(path)?
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect())
}

fn drain_messages() {
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

struct Signal(HANDLE);
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}
impl Drop for Signal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Hook(HWINEVENTHOOK);
impl Drop for Hook {
    fn drop(&mut self) {
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

fn describe(element: &IUIAutomationElement, path: &str) -> Result<Value> {
    unsafe {
        let rect = element.CurrentBoundingRectangle()?;
        Ok(json!({
            "path":path, "name":element.CurrentName()?.to_string(),
            "class":element.CurrentClassName()?.to_string(),
            "automation_id":element.CurrentAutomationId()?.to_string(),
            "control_type":element.CurrentControlType()?.0,
            "pid":element.CurrentProcessId()?,
            "hwnd":element.CurrentNativeWindowHandle()?.0 as usize,
            "rect":[rect.left,rect.top,rect.right,rect.bottom],
            "enabled":element.CurrentIsEnabled()?.as_bool(),
            "offscreen":element.CurrentIsOffscreen()?.as_bool(),
            "focusable":element.CurrentIsKeyboardFocusable()?.as_bool(),
            "has_keyboard_focus":element.CurrentHasKeyboardFocus()?.as_bool(),
            "invoke":element.GetCurrentPattern(UIA_InvokePatternId).is_ok(),
            "selection_item":element.GetCurrentPattern(UIA_SelectionItemPatternId).is_ok(),
            "legacy_default":element.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                .ok().and_then(|p|p.CurrentDefaultAction().ok()).map(|text|text.to_string()),
        }))
    }
}

fn walk(
    element: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    path: String,
    depth: usize,
    rows: &mut Vec<Value>,
) -> Result<()> {
    ensure!(
        depth <= 16 && rows.len() < 1024,
        "UIA inventory bound exceeded"
    );
    rows.push(describe(element, &path)?);
    let mut child = unsafe { walker.GetFirstChildElement(element) };
    let mut index = 0;
    while let Ok(element) = child {
        walk(&element, walker, format!("{path}.{index}"), depth + 1, rows)?;
        child = unsafe { walker.GetNextSiblingElement(&element) };
        index += 1;
    }
    Ok(())
}

fn select_path(
    root: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    path: &str,
) -> Result<IUIAutomationElement> {
    let mut steps = path.split('.');
    ensure!(steps.next() == Some("0"), "path must start with root 0");
    let mut selected = root.clone();
    for part in steps {
        let index: usize = part.parse()?;
        ensure!(index < 1024, "path index outside inventory bound");
        selected = unsafe { walker.GetFirstChildElement(&selected) }?;
        for _ in 0..index {
            selected = unsafe { walker.GetNextSiblingElement(&selected) }?;
        }
    }
    Ok(selected)
}

fn inspect_or_invoke(args: &Args) -> Result<Value> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = Com;
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }?;
    let root = unsafe { automation.ElementFromHandle(hwnd(args.panel_window)) }?;
    let walker = unsafe { automation.RawViewWalker() }?;
    let mut rows = Vec::new();
    walk(&root, &walker, "0".into(), 0, &mut rows)?;
    let mut hit_test = Vec::new();
    if args.hit_test.len() == 2 {
        let mut hit = unsafe {
            automation.ElementFromPoint(POINT {
                x: args.hit_test[0],
                y: args.hit_test[1],
            })
        }?;
        for depth in 0..8 {
            hit_test.push(describe(&hit, &format!("hit.parent.{depth}"))?);
            match unsafe { walker.GetParentElement(&hit) } {
                Ok(parent) => hit = parent,
                Err(_) => break,
            }
        }
    }
    // Persist inventory before any action, including provider failures/hangs.
    fs::write(
        args.out.with_extension("inventory.json"),
        serde_json::to_vec_pretty(&rows)?,
    )?;
    if args.action == Action::Inspect {
        return Ok(json!({"inventory":rows, "hit_test":hit_test}));
    }
    let path = args
        .element_path
        .as_deref()
        .context("action requires --element-path")?;
    let expected_name = args
        .expected_name
        .as_deref()
        .context("action requires --expected-name")?;
    let selected = select_path(&root, &walker, path)?;
    let info = describe(&selected, path)?;
    ensure!(
        info["name"].as_str() == Some(expected_name),
        "element changed: {info}"
    );
    ensure!(
        info["enabled"] == true && info["offscreen"] == false,
        "element not actionable"
    );
    ensure!(
        unsafe { GetForegroundWindow() } == hwnd(args.target_window),
        "APP not active immediately before action"
    );
    let fixture_before = fixture_entries(&args.fixture_log)?;
    let fixture_sequence = fixture_before
        .last()
        .and_then(|e| e["sequence"].as_u64())
        .unwrap_or(0);
    record(
        json!({"event":"semantic_action_start", "action":format!("{:?}",args.action),
        "timestamp_us":timestamp_us(), "target":info,"fixture_sequence":fixture_sequence,
        "foreground":unsafe{GetForegroundWindow()}.0 as usize}),
    );
    let result = unsafe {
        match args.action {
            Action::Invoke => selected
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?
                .Invoke(),
            Action::Select => selected
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )?
                .Select(),
            Action::Default => selected
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )?
                .DoDefaultAction(),
            Action::Inspect => unreachable!(),
        }
    };
    record(
        json!({"event":"semantic_action_return", "timestamp_us":timestamp_us(),
        "success":result.is_ok(), "error":result.as_ref().err().map(ToString::to_string),
        "foreground":unsafe{GetForegroundWindow()}.0 as usize}),
    );
    result?;
    Ok(
        json!({"inventory":rows, "selected":info, "fixture_sequence_before_action":fixture_sequence}),
    )
}

fn run(args: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(
        args.observe_ms <= 5000,
        "observation bound is at most 5 seconds"
    );
    ensure!(
        owner(hwnd(args.target_window)) == args.target_pid,
        "target HWND/PID changed"
    );
    ensure!(
        class(hwnd(args.target_window)) == "AnyRemote.TabsMain",
        "expected controlled tabs fixture"
    );
    let shell_pid = owner(unsafe { GetShellWindow() });
    ensure!(
        shell_pid != 0 && owner(hwnd(args.panel_window)) == shell_pid,
        "panel must belong to this session's Explorer"
    );
    ensure!(
        unsafe { IsWindowVisible(hwnd(args.panel_window)) }.as_bool(),
        "panel hidden"
    );
    if let Some(parent) = args.out.parent() {
        fs::create_dir_all(parent)?;
    }
    let before = fixture_entries(&args.fixture_log)?;
    let before_sequence = before
        .last()
        .and_then(|e| e["sequence"].as_u64())
        .unwrap_or(0);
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
    ensure!(!hook.0.is_invalid(), "foreground event hook failed");
    let signal = Arc::new(Signal(unsafe { CreateEventW(None, true, false, None) }?));
    let worker_signal = signal.clone();
    let worker_args = args.clone();
    let (send, receive) = mpsc::channel();
    record(
        json!({"event":"observation_start", "timestamp_us":timestamp_us(),
        "foreground":unsafe{GetForegroundWindow()}.0 as usize, "fixture_sequence":before_sequence}),
    );
    std::thread::spawn(move || {
        let result = inspect_or_invoke(&worker_args).map_err(|e| format!("{e:#}"));
        let _ = send.send(result);
        let _ = unsafe { SetEvent(worker_signal.0) };
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut result = None;
    while Instant::now() < deadline {
        drain_messages();
        if let Ok(value) = receive.try_recv() {
            result = Some(value);
            break;
        }
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u32::MAX as u128) as u32;
        unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[signal.0]),
                remaining,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
    }
    // A single observation interval catches posted work after Invoke returns.
    let observed_until = Instant::now() + Duration::from_millis(args.observe_ms.into());
    while Instant::now() < observed_until {
        drain_messages();
        let remaining = observed_until
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as u32;
        unsafe { MsgWaitForMultipleObjectsEx(None, remaining, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }
    drain_messages();
    drop(hook);
    let events = EVENTS.get().unwrap().lock().unwrap().clone();
    let after = fixture_entries(&args.fixture_log)?;
    let appended: Vec<_> = after
        .into_iter()
        .filter(|e| e["sequence"].as_u64().unwrap_or(0) > before_sequence)
        .collect();
    let value = json!({
        "action":format!("{:?}",args.action), "target_window":args.target_window,
        "target_pid":args.target_pid, "panel_window":args.panel_window,
        "observe_ms":args.observe_ms, "completion":result,
        "events":events, "fixture_events":appended,
        "foreground_after":unsafe{GetForegroundWindow()}.0 as usize,
        "wm_activate_observation":"fixture_events.window_activation records actual fixture WM_ACTIVATE",
        "input_injection":false, "set_focus_called":false,
    });
    fs::write(&args.out, serde_json::to_vec_pretty(&value)?)?;
    ensure!(
        result.is_some(),
        "UIA worker exceeded 20-second diagnostic deadline"
    );
    ensure!(result.unwrap().is_ok(), "UIA action failed; see output");
    Ok(())
}

fn main() -> Result<()> {
    EVENTS.set(Mutex::new(Vec::new())).unwrap();
    let args = Args::parse();
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }?;
    let result = run(&args);
    if let Err(error) = &result {
        // Preserve early guard failures separately; never overwrite evidence.
        let _ = fs::write(args.out.with_extension("error.txt"), format!("{error:#}"));
    }
    result
}
