//! VM-only UIA diagnostic: inspect a real Shell preview, then optionally invoke
//! one exposed action without pointer injection or SetFocus. The observation
//! deadline belongs to this diagnostic; it is not a product input delay.
#![windows_subsystem = "windows"]
use std::{
    ffi::c_void,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde::Serialize;
use serde_json::{Map, Value, json};
use windows::Win32::{
    Foundation::*,
    System::{Com::*, Threading::*},
    UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
};
use windows::core::{HRESULT, IUnknown, Interface};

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

fn hresult_value(result: HRESULT) -> Value {
    json!({"signed":result.0, "hex":format!("0x{:08X}",result.0 as u32)})
}

fn interface_status(result: HRESULT, has_pointer: bool) -> &'static str {
    if result.is_err() {
        "error"
    } else if has_pointer {
        "value"
    } else {
        "empty"
    }
}

#[derive(Clone, Copy, Debug)]
enum Navigation {
    Parent,
    FirstChild,
    NextSibling,
}

fn navigate(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    path: &str,
    direction: Navigation,
) -> Result<Option<IUIAutomationElement>> {
    let mut raw = std::ptr::null_mut::<c_void>();
    // Use the ABI directly: generated interface-returning wrappers turn a
    // successful null output into E_POINTER, losing the provider's HRESULT.
    let result = unsafe {
        let table = walker.vtable();
        let call = match direction {
            Navigation::Parent => table.GetParentElement,
            Navigation::FirstChild => table.GetFirstChildElement,
            Navigation::NextSibling => table.GetNextSiblingElement,
        };
        call(walker.as_raw(), element.as_raw(), &mut raw)
    };
    record(json!({
        "event":"uia_navigation", "timestamp_us":timestamp_us(), "path":path,
        "method":format!("{direction:?}"), "hresult":hresult_value(result),
        "has_pointer":!raw.is_null(), "status":interface_status(result,!raw.is_null()),
    }));
    result
        .ok()
        .with_context(|| format!("UIA {direction:?} failed at {path}"))?;
    Ok(if raw.is_null() {
        None
    } else {
        // A successful UIA call transfers one reference to this typed output.
        Some(unsafe { IUIAutomationElement::from_raw(raw) })
    })
}

fn pattern(
    element: &IUIAutomationElement,
    path: &str,
    id: UIA_PATTERN_ID,
) -> (windows::core::Result<Option<IUnknown>>, Value) {
    let mut raw = std::ptr::null_mut::<c_void>();
    let result = unsafe { (element.vtable().GetCurrentPattern)(element.as_raw(), id, &mut raw) };
    let detail = json!({
        "pattern_id":id.0, "hresult":hresult_value(result),
        "has_pointer":!raw.is_null(), "status":if result == HRESULT(UIA_E_NOTSUPPORTED as i32) {
            "unsupported"
        } else { interface_status(result,!raw.is_null()) },
    });
    record(json!({
        "event":"uia_pattern", "timestamp_us":timestamp_us(), "path":path,
        "result":detail,
    }));
    let object = result.ok().map(|()| {
        if raw.is_null() {
            None
        } else {
            // GetCurrentPattern returns an owned IUnknown on success.
            Some(unsafe { IUnknown::from_raw(raw) })
        }
    });
    (object, detail)
}

fn pattern_available(result: &windows::core::Result<Option<IUnknown>>) -> Value {
    match result {
        Ok(object) => json!(object.is_some()),
        Err(error) if error.code() == HRESULT(UIA_E_NOTSUPPORTED as i32) => json!(false),
        // Unknown/access/provider failures are not evidence of no pattern.
        Err(_) => Value::Null,
    }
}

fn property<T: Serialize>(
    path: &str,
    name: &str,
    result: windows::core::Result<T>,
    errors: &mut Map<String, Value>,
) -> Value {
    match result {
        Ok(value) => json!(value),
        Err(error) => {
            let detail = json!({"hresult":hresult_value(error.code()),"message":error.to_string()});
            errors.insert(name.to_owned(), detail.clone());
            record(json!({
                "event":"uia_property_error", "timestamp_us":timestamp_us(),
                "path":path,"property":name,"error":detail,
            }));
            Value::Null
        }
    }
}

fn describe(element: &IUIAutomationElement, path: &str) -> Value {
    let (invoke, invoke_detail) = pattern(element, path, UIA_InvokePatternId);
    let (selection, selection_detail) = pattern(element, path, UIA_SelectionItemPatternId);
    let (legacy, legacy_detail) = pattern(element, path, UIA_LegacyIAccessiblePatternId);
    let mut errors = Map::new();
    macro_rules! get {
        ($name:literal, $result:expr) => {
            property(path, $name, $result, &mut errors)
        };
    }
    unsafe {
        let legacy_default = match legacy {
            Ok(Some(object)) => get!(
                "legacy_default",
                object
                    .cast::<IUIAutomationLegacyIAccessiblePattern>()
                    .and_then(|p| p.CurrentDefaultAction())
                    .map(|text| text.to_string())
            ),
            _ => Value::Null,
        };
        let mut row = json!({
            "path":path,
            "name":get!("name", element.CurrentName().map(|text|text.to_string())),
            "class":get!("class", element.CurrentClassName().map(|text|text.to_string())),
            "automation_id":get!("automation_id", element.CurrentAutomationId().map(|text|text.to_string())),
            "provider_description":get!("provider_description", element.CurrentProviderDescription().map(|text|text.to_string())),
            "framework_id":get!("framework_id", element.CurrentFrameworkId().map(|text|text.to_string())),
            "is_control_element":get!("is_control_element", element.CurrentIsControlElement().map(|value|value.as_bool())),
            "is_content_element":get!("is_content_element", element.CurrentIsContentElement().map(|value|value.as_bool())),
            "control_type":get!("control_type", element.CurrentControlType().map(|value|value.0)),
            "pid":get!("pid", element.CurrentProcessId()),
            "hwnd":get!("hwnd", element.CurrentNativeWindowHandle().map(|value|value.0 as usize)),
            "rect":get!("rect", element.CurrentBoundingRectangle().map(|rect|[rect.left,rect.top,rect.right,rect.bottom])),
            "enabled":get!("enabled", element.CurrentIsEnabled().map(|value|value.as_bool())),
            "offscreen":get!("offscreen", element.CurrentIsOffscreen().map(|value|value.as_bool())),
            "focusable":get!("focusable", element.CurrentIsKeyboardFocusable().map(|value|value.as_bool())),
            "has_keyboard_focus":get!("has_keyboard_focus", element.CurrentHasKeyboardFocus().map(|value|value.as_bool())),
            "invoke":pattern_available(&invoke), "selection_item":pattern_available(&selection),
            "legacy_default":legacy_default,
            "patterns":{"invoke":invoke_detail,"selection_item":selection_detail,"legacy":legacy_detail},
        });
        row["property_errors"] = Value::Object(errors);
        record(json!({"event":"uia_element","timestamp_us":timestamp_us(),"element":row}));
        row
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
    rows.push(describe(element, &path));
    let mut child = navigate(walker, element, &path, Navigation::FirstChild)?;
    let mut index = 0;
    while let Some(element) = child {
        let child_path = format!("{path}.{index}");
        walk(&element, walker, child_path.clone(), depth + 1, rows)?;
        child = navigate(walker, &element, &child_path, Navigation::NextSibling)?;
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
        selected = navigate(walker, &selected, path, Navigation::FirstChild)?
            .context("selected path has no child")?;
        for _ in 0..index {
            selected = navigate(walker, &selected, path, Navigation::NextSibling)?
                .context("selected path has no next sibling")?;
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
    let walked = walk(&root, &walker, "0".into(), 0, &mut rows);
    // Keep partial inventory even if the provider fails during navigation.
    fs::write(
        args.out.with_extension("inventory.json"),
        serde_json::to_vec_pretty(&rows)?,
    )?;
    walked?;
    let mut hit_test = Vec::new();
    if args.hit_test.len() == 2 {
        let mut hit = unsafe {
            automation.ElementFromPoint(POINT {
                x: args.hit_test[0],
                y: args.hit_test[1],
            })
        }?;
        for depth in 0..8 {
            let path = format!("hit.parent.{depth}");
            hit_test.push(describe(&hit, &path));
            match navigate(&walker, &hit, &path, Navigation::Parent)? {
                Some(parent) => hit = parent,
                None => break,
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
    let info = describe(&selected, path);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_com_outputs_preserve_failure_vs_end_of_tree() {
        assert_eq!(interface_status(S_OK, false), "empty");
        assert_eq!(interface_status(S_FALSE, false), "empty");
        assert_eq!(interface_status(S_OK, true), "value");
        assert_eq!(interface_status(S_FALSE, true), "value");
        assert_eq!(interface_status(E_ACCESSDENIED, false), "error");
        assert_eq!(interface_status(E_FAIL, true), "error");
    }

    #[test]
    fn access_failure_is_not_reported_as_unsupported_pattern() {
        assert_eq!(pattern_available(&Ok(None)), json!(false));
        assert_eq!(
            pattern_available(&Err(windows::core::Error::from_hresult(HRESULT(
                UIA_E_NOTSUPPORTED as i32
            )))),
            json!(false)
        );
        assert_eq!(
            pattern_available(&Err(windows::core::Error::from_hresult(E_ACCESSDENIED))),
            Value::Null
        );
    }
}
