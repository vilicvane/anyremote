//! Narrow secure-desktop probe for a LocalSystem helper in the target session.
//!
//! The caller must attribute the expected consent PID to its own test request.
//! These APIs cannot identify which elevation request a consent process represents.
//! Input is never targeted atomically to an HWND: the checks reduce, but cannot
//! eliminate, a desktop/foreground change between the final check and SendInput.

use std::{
    mem::size_of,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT},
        Security::{
            GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser,
            WinLocalSystemSid,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
                GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
                PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationTreeWalker,
                UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId,
                UIA_TextPatternId, UIA_ValuePatternId,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput, VK_CONTROL,
                VK_ESCAPE, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RBUTTON, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::{
                EnumChildWindows, EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow,
                GetSystemMetrics, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
                IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN, WindowFromPoint,
            },
        },
    },
    core::{BOOL, Interface, PWSTR},
};

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedDesktop(HDESK);
impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}

/// Read-only context, including an independently queried WTS session lock flag.
/// Desktop-name or WTS errors are surfaced, never interpreted as "unlocked".
pub fn desktop_info() -> Result<Value> {
    let snapshot = crate::session::snapshot();
    let station = unsafe { GetProcessWindowStation() }.context("get window station")?;
    let thread_desktop =
        unsafe { GetThreadDesktop(GetCurrentThreadId()) }.context("get thread desktop")?;
    let input = OwnedDesktop(
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
            .context("open input desktop for identity")?,
    );
    Ok(json!({
        "process_id": snapshot["process_id"],
        "session_id": snapshot["process_session"]["id"],
        "window_station": object_name(HANDLE(station.0))?,
        "thread_desktop": object_name(HANDLE(thread_desktop.0))?,
        "input_desktop": object_name(HANDLE(input.0.0))?,
        "session_lock": snapshot["process_session"]["lock"],
        "session_connection": snapshot["process_session"]["connection"],
        "os": snapshot["os"],
        "caller_is_local_system": is_local_system()?,
        "caller_token": snapshot["process_token"],
    }))
}

fn secure_context() -> Result<Value> {
    let info = desktop_info()?;
    ensure!(
        info["caller_is_local_system"] == true,
        "helper identity is not LocalSystem"
    );
    ensure!(
        info["os"]["major"]
            .as_u64()
            .is_some_and(|major| major >= 10),
        "secure-input probe requires confirmed Windows 10 or later"
    );
    ensure!(
        info["session_id"].as_u64().is_some_and(|id| id > 0),
        "helper must run in a known nonzero interactive session"
    );
    ensure!(
        info["window_station"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("WinSta0")),
        "helper is not in WinSta0"
    );
    ensure!(
        info["thread_desktop"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("Winlogon")),
        "caller thread is not attached to Winlogon"
    );
    ensure!(
        info["input_desktop"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("Winlogon")),
        "active input desktop is not Winlogon"
    );
    ensure!(
        info["session_lock"]["locked"] == false,
        "WTS does not confirm the target session is unlocked; refusing lock-screen access"
    );
    ensure!(
        info["session_lock"]["connection_state_value"] == 0,
        "WTS does not confirm the target session is active"
    );
    Ok(info)
}

/// Enumerate only the caller's current secure desktop, while its session is
/// unlocked. Child captions use GetWindowTextW; no control text messages, UIA
/// calls, credential reads or actions are sent to another process.
pub fn inspect() -> Result<Value> {
    let info = secure_context()?;
    let mut windows = WindowList::default();
    unsafe {
        EnumWindows(
            Some(enum_visible),
            LPARAM((&mut windows as *mut WindowList) as isize),
        )
    }
    .context("enumerate current secure-desktop windows")?;
    let foreground = unsafe { GetForegroundWindow() };
    let mut entries = Vec::with_capacity(windows.handles.len());
    for window in windows.handles {
        let mut entry = window_info(window);
        let mut children = WindowList::default();
        // EnumChildWindows reports descendants. It has no reliable error result
        // when there are no children, so use the callback's collected metadata.
        unsafe {
            let _ = EnumChildWindows(
                Some(window),
                Some(enum_visible),
                LPARAM((&mut children as *mut WindowList) as isize),
            );
        }
        entry["children"] = json!(
            children
                .handles
                .into_iter()
                .map(window_info)
                .collect::<Vec<_>>()
        );
        entry["children_truncated"] = json!(children.truncated);
        entries.push(entry);
    }
    // A transition during enumeration invalidates the observation for control.
    let after = secure_context()?;
    ensure!(
        after["session_id"] == info["session_id"],
        "session changed during inspection"
    );
    Ok(
        json!({"desktop": info, "foreground_hwnd": foreground.0 as usize,
        "windows": entries, "windows_truncated": windows.truncated,
        "after_desktop": after}),
    )
}

struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Read the UIA raw-view descendants of the verified consent foreground window.
/// No focus change, pattern invocation, text/value read, or details expansion is
/// performed. Run on a fresh MTA-compatible thread already on Winlogon.
///
/// Names/help text are observations, not request-identity proof. In particular,
/// an executable's description can contain arbitrary text. A caller binding an
/// approval must verify the dedicated program-location field, not search this
/// whole JSON document for a path substring.
pub fn consent_uia(expected_pid: u32) -> Result<Value> {
    let target = ConsentTarget::validate(expected_pid)?;
    let before = target.revalidate()?;
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .context("initialize UIA MTA apartment on caller thread")?;
    let _apartment = ComApartment;
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .context("create UI Automation client")?;
    unsafe {
        automation.SetAutoSetFocus(false)?;
        automation.SetConnectionTimeout(1000)?;
        automation.SetTransactionTimeout(500)?;
    }
    let root = unsafe { automation.ElementFromHandle(target.foreground) }
        .context("get verified consent UIA root")?;
    ensure!(
        unsafe { root.CurrentProcessId() }? == expected_pid as i32,
        "consent UIA root belongs to another process"
    );
    let walker = unsafe { automation.RawViewWalker() }.context("get UIA raw-view walker")?;
    let mut traversal = UiaTraversal {
        expected_pid,
        nodes: 0,
        errors: 0,
        truncated: false,
        deadline: Instant::now() + Duration::from_secs(6),
    };
    let tree = uia_node(&root, &walker, &mut traversal, 0, "0".to_string());
    let after = target.revalidate()?;
    Ok(json!({
        "expected_pid":expected_pid, "root_hwnd":target.foreground.0 as usize,
        "process_image":target.image, "view":"raw", "root":tree,
        "node_count":traversal.nodes, "error_count":traversal.errors,
        "truncated":traversal.truncated, "complete":!traversal.truncated && traversal.errors == 0,
        "limits":{"nodes":512,"depth":32,"soft_deadline_ms":6000,"connection_timeout_ms":1000,"transaction_timeout_ms":500},
        "desktop_before":before,"desktop_after":after,
        "actions_performed":false,"credential_values_read":false,
    }))
}

/// Expand only the observed "Show more details" hyperlink of the fixed probe.
/// This exposes request-location evidence; it never approves elevation. The
/// accepted IDs, labels and types were observed in the local 2026-10-01 UIA
/// snapshot. Other layouts/languages fail closed pending their own inspection.
pub fn expand_consent_details(expected_pid: u32) -> Result<Value> {
    const PROBE_NAME: &str = "anyremote-uac-target.exe";
    const COLLAPSED_LABEL: &str = "Show more details";

    // Hold this process handle throughout both snapshots and the click to retain
    // the original process identity, including during the bounded observation.
    let target = ConsentTarget::validate(expected_pid)?;
    let before = consent_uia(expected_pid)?;
    ensure!(before["complete"] == true, "consent UIA tree is incomplete");
    ensure!(
        before["root_hwnd"].as_u64() == Some(target.foreground.0 as u64),
        "consent foreground changed before details inspection"
    );
    let root = &before["root"];
    let program = unique_uia_node(root, "ProgramName")?;
    ensure!(
        program["name"] == PROBE_NAME
            && program["class_name"] == "TextBlock"
            && program["control_type"] == 50020
            && program["process_id"] == expected_pid
            && program["offscreen"] == false
            && program["is_password"] == false,
        "ProgramName is not the observed fixed probe identity"
    );
    let link = unique_uia_node(root, "ShowHideDetails")?;
    ensure!(
        link["name"] == COLLAPSED_LABEL
            && link["class_name"] == "Hyperlink"
            && link["control_type"] == 50005
            && link["process_id"] == expected_pid
            && link["enabled"] == true
            && link["offscreen"] == false
            && link["is_password"] == false,
        "details link is not the observed enabled, visible, collapsed hyperlink"
    );
    ensure!(
        link["supported_patterns"]
            .as_array()
            .is_some_and(|patterns| patterns.iter().any(|pattern| pattern == "invoke")),
        "details hyperlink does not expose its observed invoke pattern"
    );
    let bounds = uia_rect(link)?;
    let root_bounds = uia_rect(root)?;
    ensure!(
        bounds.left >= root_bounds.left
            && bounds.top >= root_bounds.top
            && bounds.right <= root_bounds.right
            && bounds.bottom <= root_bounds.bottom,
        "details hyperlink lies outside the consent UIA root"
    );
    let x = i32::try_from((i64::from(bounds.left) + i64::from(bounds.right)) / 2)?;
    let y = i32::try_from((i64::from(bounds.top) + i64::from(bounds.bottom)) / 2)?;
    let selected = link.clone();
    target.revalidate()?;
    let click = click_consent(expected_pid, x, y)?;

    // The one click is never retried. Allow at most three read-only observations
    // for the UI transition, with each UIA traversal retaining its own limits.
    let mut after = Value::Null;
    let mut after_fields = Vec::new();
    let mut observations = 0;
    let mut link_changed = false;
    if click["all_events_inserted"] == true {
        for _ in 0..3 {
            thread::sleep(Duration::from_millis(100));
            observations += 1;
            match target.revalidate().and_then(|_| consent_uia(expected_pid)) {
                Ok(snapshot) => {
                    if snapshot["complete"] == true {
                        link_changed = unique_uia_node(&snapshot["root"], "ShowHideDetails")
                            .ok()
                            .and_then(|node| node["name"].as_str())
                            .is_some_and(|name| name != COLLAPSED_LABEL);
                    }
                    after = snapshot;
                    if link_changed {
                        break;
                    }
                }
                Err(error) => {
                    after = json!({"error":format!("{error:#}")});
                    break;
                }
            }
        }
    } else {
        after = json!({"skipped":"incomplete input insertion; inspect release_cleanup before further actions"});
    }
    if after["root"].is_object() {
        collect_uia_fields(&after["root"], &mut after_fields);
    }
    Ok(json!({
        "action":"expand_consent_details", "expected_pid":expected_pid,
        "fixed_probe_name":PROBE_NAME,"selected_element":selected,
        "uia_before":before,"click":click,"uia_after":after,
        "after_fields":after_fields,"after_observation_count":observations,
        "details_link_text_changed":link_changed,
        "approval_attempted":false,"program_location_verified":false,
    }))
}

/// Approve only the already-expanded prompt for the fixed, no-argument probe at
/// the caller's protected executable path. The caller must verify the file hash
/// and ACL and hold the staged file against replacement throughout this call.
/// The exact English location field was observed in the local UIA evidence;
/// different formatting/languages fail closed. This function never expands UI.
pub fn approve_fixed_probe(expected_pid: u32, expected_executable: &Path) -> Result<Value> {
    let target = ConsentTarget::validate(expected_pid)?;
    let before = consent_uia(expected_pid)?;
    ensure!(
        before["root_hwnd"].as_u64() == Some(target.foreground.0 as u64),
        "consent foreground changed before approval inspection"
    );
    let binding = bind_fixed_probe_approval(&before, expected_pid, expected_executable)?;
    target.revalidate()?;
    let click = click_consent(expected_pid, binding.point.x, binding.point.y)?;
    Ok(json!({
        "action":"approve_fixed_probe", "expected_pid":expected_pid,
        "expected_executable":binding.expected_executable,
        "expected_program_location":binding.expected_location,
        "identity_binding":{
            "program_name":binding.program,
            "program_location":binding.location,
            "method":"exact ExpandedTextLine name equality; no substring or argument matching",
            "program_location_verified":true,
            "file_hash_acl_and_replacement_protection":"caller_responsibility",
        },
        "selected_element":binding.button, "uia_before":before,
        "all_events_inserted":click["all_events_inserted"],
        "click":click, "approval_attempted":true,
        "elevated_target_execution_verified":false,
    }))
}

struct FixedProbeApproval {
    expected_executable: String,
    expected_location: String,
    program: Value,
    location: Value,
    button: Value,
    point: POINT,
}

/// Pure data validation kept separate so rejecting misleading names and paths
/// can be tested without a desktop, UAC prompt, or any input injection.
fn bind_fixed_probe_approval(
    snapshot: &Value,
    expected_pid: u32,
    expected_executable: &Path,
) -> Result<FixedProbeApproval> {
    const PROBE_NAME: &str = "anyremote-uac-target.exe";
    ensure!(expected_pid != 0, "expected consent PID must be nonzero");
    ensure!(
        expected_executable.is_absolute(),
        "expected executable path must be absolute"
    );
    ensure!(
        expected_executable
            .file_name()
            .and_then(|name| name.to_str())
            == Some(PROBE_NAME),
        "only the fixed anyremote-uac-target.exe basename may be approved"
    );
    let expected_path = expected_executable
        .to_str()
        .context("expected executable path is not Unicode")?;
    ensure!(
        !expected_path
            .chars()
            .any(|ch| matches!(ch, '\0' | '"' | '\r' | '\n')),
        "expected executable path contains invalid location-field characters"
    );
    let expected_location = format!("Program location: \"{expected_path}\"");
    ensure!(
        snapshot["complete"] == true
            && snapshot["truncated"] == false
            && snapshot["error_count"] == 0,
        "approval requires a complete, error-free consent UIA tree"
    );
    ensure!(
        snapshot["expected_pid"] == expected_pid && snapshot["root"]["process_id"] == expected_pid,
        "approval UIA root does not match the expected consent PID"
    );
    let root = &snapshot["root"];
    let program = unique_uia_node(root, "ProgramName")?;
    ensure!(
        program["name"] == PROBE_NAME
            && program["class_name"] == "TextBlock"
            && program["control_type"] == 50020
            && program["process_id"] == expected_pid
            && program["offscreen"] == false
            && program["is_password"] == false,
        "ProgramName does not match the fixed probe"
    );
    let location = unique_uia_node(root, "ExpandedTextLine")?;
    ensure!(
        location["class_name"] == "TextBlock"
            && location["control_type"] == 50020
            && location["process_id"] == expected_pid
            && location["offscreen"] == false
            && location["is_password"] == false,
        "ExpandedTextLine is not the observed visible program-location field"
    );
    ensure!(
        location["name"].as_str() == Some(expected_location.as_str()),
        "ExpandedTextLine does not exactly match the protected executable location"
    );
    let button = unique_uia_node(root, "OkButton")?;
    ensure!(
        button["name"] == "Yes"
            && button["class_name"] == "Button"
            && button["control_type"] == 50000
            && button["process_id"] == expected_pid
            && button["enabled"] == true
            && button["offscreen"] == false
            && button["is_password"] == false,
        "OkButton is not the observed enabled, visible Yes button"
    );
    ensure!(
        button["supported_patterns"]
            .as_array()
            .is_some_and(|patterns| patterns.iter().any(|pattern| pattern == "invoke")),
        "OkButton does not expose the observed invoke pattern"
    );
    let bounds = uia_rect(button)?;
    let root_bounds = uia_rect(root)?;
    ensure!(
        bounds.left >= root_bounds.left
            && bounds.top >= root_bounds.top
            && bounds.right <= root_bounds.right
            && bounds.bottom <= root_bounds.bottom,
        "OkButton lies outside the consent UIA root"
    );
    let point = POINT {
        x: i32::try_from((i64::from(bounds.left) + i64::from(bounds.right)) / 2)?,
        y: i32::try_from((i64::from(bounds.top) + i64::from(bounds.bottom)) / 2)?,
    };
    Ok(FixedProbeApproval {
        expected_executable: expected_path.to_string(),
        expected_location,
        program: program.clone(),
        location: location.clone(),
        button: button.clone(),
        point,
    })
}

fn unique_uia_node<'a>(root: &'a Value, automation_id: &str) -> Result<&'a Value> {
    let mut matches = Vec::new();
    collect_uia_matches(root, automation_id, &mut matches);
    ensure!(
        matches.len() == 1,
        "expected exactly one UIA {automation_id} node; found {}",
        matches.len()
    );
    Ok(matches[0])
}

fn collect_uia_matches<'a>(node: &'a Value, automation_id: &str, matches: &mut Vec<&'a Value>) {
    if node["automation_id"] == automation_id {
        matches.push(node);
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            collect_uia_matches(child, automation_id, matches);
        }
    }
}

fn uia_rect(node: &Value) -> Result<RECT> {
    let coordinate = |name: &str| -> Result<i32> {
        i32::try_from(
            node["physical_rect"][name]
                .as_i64()
                .with_context(|| format!("missing UIA rectangle {name}"))?,
        )
        .with_context(|| format!("UIA rectangle {name} is outside i32 range"))
    };
    let rect = RECT {
        left: coordinate("left")?,
        top: coordinate("top")?,
        right: coordinate("right")?,
        bottom: coordinate("bottom")?,
    };
    ensure!(
        rect.right > rect.left && rect.bottom > rect.top,
        "UIA rectangle is empty"
    );
    Ok(rect)
}

fn collect_uia_fields(node: &Value, fields: &mut Vec<Value>) {
    if node["automation_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty())
    {
        fields.push(
            json!({"automation_id":node["automation_id"],"name":node["name"],
            "node_path":node["node_path"],"control_type":node["control_type"],
            "physical_rect":node["physical_rect"]}),
        );
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            collect_uia_fields(child, fields);
        }
    }
}

struct UiaTraversal {
    expected_pid: u32,
    nodes: usize,
    errors: usize,
    truncated: bool,
    deadline: Instant,
}

fn uia_field<T>(
    result: windows::core::Result<T>,
    convert: impl FnOnce(T) -> Value,
    traversal: &mut UiaTraversal,
) -> Value {
    match result {
        Ok(value) => convert(value),
        Err(error) => {
            traversal.errors += 1;
            json!({"error":error.to_string(),"hresult":format!("0x{:08X}",error.code().0 as u32)})
        }
    }
}

fn uia_node(
    element: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    traversal: &mut UiaTraversal,
    depth: usize,
    path: String,
) -> Value {
    if depth > 32 || traversal.nodes >= 512 || Instant::now() >= traversal.deadline {
        traversal.truncated = true;
        return json!({"node_path":path,"truncated":true});
    }
    traversal.nodes += 1;
    let pid = unsafe { element.CurrentProcessId() };
    if pid.as_ref().ok().copied() != Some(traversal.expected_pid as i32) {
        traversal.errors += 1;
        return json!({"node_path":path,"excluded":"element process is not the expected consent process",
            "process_id":pid.ok()});
    }
    let mut node = json!({"node_path":path,"process_id":traversal.expected_pid});
    let password = unsafe { element.CurrentIsPassword() };
    // When a provider cannot classify a password field, keep only structural
    // metadata. Never query ValuePattern/TextPattern contents or legacy values.
    let allow_labels = password.as_ref().is_ok_and(|value| !value.as_bool());
    node["is_password"] = uia_field(password, |value| json!(value.as_bool()), traversal);
    node["automation_id"] = uia_field(
        unsafe { element.CurrentAutomationId() },
        |value| json!(value.to_string()),
        traversal,
    );
    node["control_type"] = uia_field(
        unsafe { element.CurrentControlType() },
        |value| json!(value.0),
        traversal,
    );
    node["class_name"] = uia_field(
        unsafe { element.CurrentClassName() },
        |value| json!(value.to_string()),
        traversal,
    );
    node["native_hwnd"] = uia_field(
        unsafe { element.CurrentNativeWindowHandle() },
        |value| json!(value.0 as usize),
        traversal,
    );
    node["physical_rect"] = uia_field(
        unsafe { element.CurrentBoundingRectangle() },
        |value| json!({"left":value.left,"top":value.top,"right":value.right,"bottom":value.bottom}),
        traversal,
    );
    node["enabled"] = uia_field(
        unsafe { element.CurrentIsEnabled() },
        |value| json!(value.as_bool()),
        traversal,
    );
    node["offscreen"] = uia_field(
        unsafe { element.CurrentIsOffscreen() },
        |value| json!(value.as_bool()),
        traversal,
    );
    if allow_labels {
        node["name"] = uia_field(
            unsafe { element.CurrentName() },
            |value| json!(value.to_string()),
            traversal,
        );
        node["help_text"] = uia_field(
            unsafe { element.CurrentHelpText() },
            |value| json!(value.to_string()),
            traversal,
        );
    } else {
        node["labels_omitted"] = json!(true);
    }
    let mut supported = Vec::new();
    let mut unsupported = serde_json::Map::new();
    for (name, id) in [
        ("invoke", UIA_InvokePatternId),
        ("expand_collapse", UIA_ExpandCollapsePatternId),
        ("legacy_accessible", UIA_LegacyIAccessiblePatternId),
        ("value", UIA_ValuePatternId),
        ("text", UIA_TextPatternId),
    ] {
        // Querying the pattern interface never invokes it or reads its contents.
        match unsafe { element.GetCurrentPattern(id) } {
            Ok(_) => supported.push(name),
            Err(error) => {
                unsupported.insert(
                    name.to_string(),
                    json!(format!("0x{:08X}", error.code().0 as u32)),
                );
            }
        }
    }
    node["supported_patterns"] = json!(supported);
    node["unavailable_pattern_hresult"] = Value::Object(unsupported);
    let mut children = Vec::new();
    let mut next = uia_relation(walker, element, true);
    loop {
        let child = match next {
            Ok(Some(child)) => child,
            Ok(None) => break,
            Err(error) => {
                traversal.errors += 1;
                node["children_error"] = json!({"message":error.to_string(),"hresult":format!("0x{:08X}",error.code().0 as u32)});
                break;
            }
        };
        if depth >= 32 || traversal.nodes >= 512 || Instant::now() >= traversal.deadline {
            traversal.truncated = true;
            node["children_truncated"] = json!(true);
            break;
        }
        let child_path = format!("{path}/{}", children.len());
        children.push(uia_node(&child, walker, traversal, depth + 1, child_path));
        next = uia_relation(walker, &child, false);
    }
    node["children"] = json!(children);
    node
}

fn uia_relation(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    first_child: bool,
) -> windows::core::Result<Option<IUIAutomationElement>> {
    // The native methods return S_OK plus a null interface at the end of a list.
    // Preserve that distinction from a real provider failure; the generated
    // non-optional projection converts a null result into an error.
    let mut result = std::ptr::null_mut();
    let status = unsafe {
        if first_child {
            (walker.vtable().GetFirstChildElement)(walker.as_raw(), element.as_raw(), &mut result)
        } else {
            (walker.vtable().GetNextSiblingElement)(walker.as_raw(), element.as_raw(), &mut result)
        }
    };
    status.ok()?;
    Ok(if result.is_null() {
        None
    } else {
        Some(unsafe { IUIAutomationElement::from_raw(result) })
    })
}

/// Insert exactly one Escape down/up pair after validating the expected consent
/// process. A partial pair can receive one guarded release-only cleanup event.
/// inserted_count=2 means injection succeeded, not that UAC was canceled.
pub fn cancel_consent(expected_pid: u32) -> Result<Value> {
    let target = ConsentTarget::validate(expected_pid)?;
    ensure_idle_modifiers()?;
    ensure!(
        unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) } >= 0,
        "Escape is already held; refusing to alter its state"
    );
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    let before = target.revalidate()?;
    let inserted = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    let cleanup = release_partial(&target, inserted == 1, inputs[1]);
    Ok(input_result(
        "escape",
        &target,
        before,
        inserted,
        inputs.len(),
        json!({"release_cleanup":cleanup}),
    ))
}

/// Click only a caller-supplied point inside the expected consent foreground
/// window. There is no button discovery, default approval, or automatic retry.
/// The caller must visually verify the requested test prompt and chosen button.
pub fn click_consent(expected_pid: u32, x: i32, y: i32) -> Result<Value> {
    let target = ConsentTarget::validate(expected_pid)?;
    ensure_idle_modifiers()?;
    let point = POINT { x, y };
    let mut rect = RECT::default();
    unsafe { GetWindowRect(target.foreground, &mut rect) }.context("get consent bounds")?;
    ensure!(
        x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom,
        "click is outside the expected consent window"
    );
    let hit = unsafe { WindowFromPoint(point) };
    ensure!(
        window_pid(hit) == expected_pid,
        "click point does not hit the expected consent process"
    );
    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor) }.context("record cursor before click")?;
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ensure!(width > 1 && height > 1, "invalid virtual screen bounds");
    let px = i64::from(x) - i64::from(left);
    let py = i64::from(y) - i64::from(top);
    ensure!(
        px >= 0 && px < i64::from(width) && py >= 0 && py < i64::from(height),
        "click is outside virtual screen"
    );
    let dx = ((px * 65535 + i64::from(width - 1) / 2) / i64::from(width - 1)) as i32;
    let dy = ((py * 65535 + i64::from(height - 1) / 2) / i64::from(height - 1)) as i32;
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_LEFTDOWN,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: MOUSEEVENTF_LEFTUP,
                    ..Default::default()
                },
            },
        },
    ];
    let before = target.revalidate()?;
    // Repeat the point checks after the slower WTS/token queries, immediately
    // before injecting. SendInput itself still has no target-HWND parameter.
    let mut final_rect = RECT::default();
    unsafe { GetWindowRect(target.foreground, &mut final_rect) }
        .context("recheck consent bounds")?;
    ensure!(
        x >= final_rect.left
            && x < final_rect.right
            && y >= final_rect.top
            && y < final_rect.bottom,
        "consent window moved away from click point"
    );
    ensure!(
        window_pid(unsafe { WindowFromPoint(point) }) == expected_pid,
        "click target changed"
    );
    ensure!(
        unsafe { GetForegroundWindow() } == target.foreground,
        "foreground changed before click"
    );
    let inserted = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    let cleanup = release_partial(&target, inserted == 2, inputs[2]);
    Ok(input_result(
        "click",
        &target,
        before,
        inserted,
        inputs.len(),
        json!({
            "point": {"x":x,"y":y}, "normalized_point": {"x":dx,"y":dy},
            "virtual_screen": {"left":left,"top":top,"width":width,"height":height},
            "prior_cursor": {"x":cursor.x,"y":cursor.y}, "cursor_restored":false,
            "release_cleanup":cleanup,
        }),
    ))
}

fn release_partial(target: &ConsentTarget, needed: bool, release: INPUT) -> Value {
    if !needed {
        return json!({"needed":false,"attempted":false,"manual_release_required":false});
    }
    match target.revalidate() {
        Ok(info) => {
            let inserted = unsafe { SendInput(&[release], size_of::<INPUT>() as i32) };
            json!({"needed":true,"attempted":true,"event":"release_only",
                "inserted_count":inserted,"desktop_guard":info,
                "manual_release_required":inserted != 1})
        }
        Err(error) => json!({"needed":true,"attempted":false,
            "guard_error":format!("{error:#}"),"manual_release_required":true}),
    }
}

struct ConsentTarget {
    pid: u32,
    session_id: u32,
    foreground: HWND,
    image: String,
    // Keeping this object open prevents PID reuse during the operation.
    process: OwnedHandle,
}

impl ConsentTarget {
    fn validate(pid: u32) -> Result<Self> {
        ensure!(pid != 0, "expected consent PID must be nonzero");
        let info = secure_context()?;
        let session_id = info["session_id"]
            .as_u64()
            .context("missing helper session ID")? as u32;
        let process = OwnedHandle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .context("open expected consent process")?,
        );
        let image = process_image(process.0)?;
        let expected_image = consent_system_path()?;
        ensure!(
            image.eq_ignore_ascii_case(&expected_image),
            "expected process is not system-directory consent.exe: {image}"
        );
        let mut process_session = 0;
        unsafe { ProcessIdToSessionId(pid, &mut process_session) }
            .context("query consent session")?;
        ensure!(
            process_session == session_id,
            "consent process belongs to another session"
        );
        let foreground = unsafe { GetForegroundWindow() };
        ensure!(
            !foreground.0.is_null() && window_pid(foreground) == pid,
            "foreground does not belong to expected consent PID"
        );
        ensure!(
            unsafe { IsWindowVisible(foreground) }.as_bool(),
            "expected consent foreground is not visible"
        );
        Ok(Self {
            pid,
            session_id,
            foreground,
            image,
            process,
        })
    }

    fn revalidate(&self) -> Result<Value> {
        let info = secure_context()?;
        ensure!(
            info["session_id"].as_u64() == Some(u64::from(self.session_id)),
            "helper session changed"
        );
        ensure!(
            process_image(self.process.0)?.eq_ignore_ascii_case(&self.image),
            "consent image identity changed"
        );
        let foreground = unsafe { GetForegroundWindow() };
        ensure!(
            foreground == self.foreground && window_pid(foreground) == self.pid,
            "expected consent window is no longer foreground"
        );
        ensure!(
            unsafe { IsWindowVisible(foreground) }.as_bool(),
            "consent window is no longer visible"
        );
        Ok(info)
    }
}

fn input_result(
    action: &str,
    target: &ConsentTarget,
    before: Value,
    inserted: u32,
    requested: usize,
    details: Value,
) -> Value {
    let foreground = unsafe { GetForegroundWindow() };
    let after = match desktop_info() {
        Ok(value) => value,
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    json!({
        "action": action, "expected_pid": target.pid, "expected_hwnd": target.foreground.0 as usize,
        "process_image": target.image, "image_check": "exact_GetSystemDirectoryW_consent_exe_path",
        "authenticode_verified": false, "foreground_confirmed_before":true,
        "desktop_before": before, "desktop_after": after,
        "requested_count": requested, "inserted_count": inserted,
        "all_events_inserted": inserted as usize == requested,
        "retry_performed":false, "uac_outcome_verified":false,
        "foreground_after": {"hwnd":foreground.0 as usize,"pid":window_pid(foreground)},
        "details":details,
    })
}

fn ensure_idle_modifiers() -> Result<()> {
    for key in [
        VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN, VK_LBUTTON, VK_RBUTTON,
    ] {
        ensure!(
            unsafe { GetAsyncKeyState(i32::from(key.0)) } >= 0,
            "key/button {} is held; refusing to alter active input",
            key.0
        );
    }
    Ok(())
}

#[derive(Default)]
struct WindowList {
    handles: Vec<HWND>,
    truncated: bool,
}

unsafe extern "system" fn enum_visible(window: HWND, parameter: LPARAM) -> BOOL {
    let list = unsafe { &mut *(parameter.0 as *mut WindowList) };
    if unsafe { IsWindowVisible(window) }.as_bool() {
        if list.handles.len() < 256 {
            list.handles.push(window);
        } else {
            list.truncated = true;
        }
    }
    // Keep returning true so hitting our cap is not misreported as an API error.
    BOOL(1)
}

fn window_pid(window: HWND) -> u32 {
    if window.0.is_null() {
        return 0;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    pid
}

fn window_info(window: HWND) -> Value {
    let pid = window_pid(window);
    let mut class = vec![0_u16; 256];
    let class_len = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
    let mut title = vec![0_u16; 1024];
    let title_len = unsafe { GetWindowTextW(window, &mut title) }.max(0) as usize;
    let mut rect = RECT::default();
    let bounds = match unsafe { GetWindowRect(window, &mut rect) } {
        Ok(()) => json!({"left":rect.left,"top":rect.top,"right":rect.right,"bottom":rect.bottom}),
        Err(error) => json!({"error":error.to_string()}),
    };
    let image = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => match process_image(OwnedHandle(handle).0) {
            Ok(path) => json!(path),
            Err(error) => json!({"error":format!("{error:#}")}),
        },
        Err(error) => json!({"error":error.to_string()}),
    };
    json!({"hwnd":window.0 as usize,"pid":pid,
        "class":String::from_utf16_lossy(&class[..class_len]),
        "title":String::from_utf16_lossy(&title[..title_len]),
        "process_image":image,"rect":bounds})
}

fn process_image(process: HANDLE) -> Result<String> {
    let mut buffer = vec![0_u16; 32768];
    let mut length = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }
    .context("query process image path")?;
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
}

fn consent_system_path() -> Result<String> {
    let mut buffer = vec![0_u16; 32768];
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    ensure!(
        length > 0 && length < buffer.len(),
        "GetSystemDirectoryW did not return a valid path"
    );
    Ok(format!(
        "{}\\consent.exe",
        String::from_utf16_lossy(&buffer[..length])
    ))
}

fn object_name(object: HANDLE) -> Result<String> {
    let mut bytes = 0;
    unsafe {
        let _ = GetUserObjectInformationW(object, UOI_NAME, None, 0, Some(&mut bytes));
    }
    ensure!(
        bytes > 0 && bytes <= 65536,
        "invalid user-object name length: {bytes}"
    );
    let mut buffer = vec![0_u16; (bytes as usize).div_ceil(size_of::<u16>())];
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * size_of::<u16>()) as u32,
            None,
        )
    }
    .context("query desktop/window-station name")?;
    let length = buffer
        .iter()
        .position(|&value| value == 0)
        .unwrap_or(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..length]))
}

fn is_local_system() -> Result<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("open helper process token")?;
    let token = OwnedHandle(token);
    let mut bytes = 0;
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut bytes);
    }
    if (bytes as usize) < size_of::<TOKEN_USER>() {
        bail!("token user has an invalid buffer length");
    }
    let mut storage = vec![0_usize; (bytes as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )
    }
    .context("query helper token user")?;
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    Ok(unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid) }.as_bool())
}

#[cfg(test)]
mod approval_binding_tests {
    use super::*;

    const PID: u32 = 48564;
    const EXECUTABLE: &str = r"C:\ProgramData\AnyRemoteUacProbe-test\anyremote-uac-target.exe";

    fn location(path: &str) -> String {
        format!("Program location: \"{path}\"")
    }

    fn snapshot(program_location: &str) -> Value {
        let node = |id: &str, name: &str, class: &str, control_type: i32| {
            json!({
                "automation_id":id,"name":name,"class_name":class,"control_type":control_type,
                "process_id":PID,"enabled":true,"offscreen":false,"is_password":false,
                "physical_rect":{"left":100,"top":200,"right":200,"bottom":250},
                "supported_patterns":["invoke"],"children":[],
            })
        };
        json!({
            "complete":true,"truncated":false,"error_count":0,"expected_pid":PID,
            "root":{
                "process_id":PID,"physical_rect":{"left":0,"top":0,"right":400,"bottom":400},
                "children":[
                    node("ProgramName","anyremote-uac-target.exe","TextBlock",50020),
                    node("ExpandedTextLine",program_location,"TextBlock",50020),
                    node("OkButton","Yes","Button",50000),
                ],
            },
        })
    }

    #[test]
    fn approval_accepts_only_the_exact_observed_location_field() {
        let data = snapshot(&location(EXECUTABLE));
        let binding = bind_fixed_probe_approval(&data, PID, Path::new(EXECUTABLE)).unwrap();
        assert_eq!(binding.expected_executable, EXECUTABLE);
        assert_eq!(binding.expected_location, location(EXECUTABLE));
        assert_eq!((binding.point.x, binding.point.y), (150, 225));
    }

    #[test]
    fn approval_rejects_the_same_basename_at_another_path() {
        let other = r"C:\Users\Public\anyremote-uac-target.exe";
        assert!(
            bind_fixed_probe_approval(&snapshot(&location(other)), PID, Path::new(EXECUTABLE))
                .is_err()
        );
    }

    #[test]
    fn approval_rejects_arguments_and_extra_location_text() {
        for text in [
            format!("{} --unexpected", location(EXECUTABLE)),
            location(&format!("{EXECUTABLE} --unexpected")),
            format!("{}\n", location(EXECUTABLE)),
        ] {
            assert!(
                bind_fixed_probe_approval(&snapshot(&text), PID, Path::new(EXECUTABLE)).is_err()
            );
        }
    }

    #[test]
    fn approval_does_not_accept_a_path_from_a_forged_description() {
        let mut data = snapshot(&location(r"C:\Users\Public\anyremote-uac-target.exe"));
        // The trusted path is present elsewhere in the tree, as it could be in
        // an executable's arbitrary display description. The real field differs.
        data["root"]["children"][0]["help_text"] = json!(location(EXECUTABLE));
        data["root"]["description"] = json!(location(EXECUTABLE));
        assert!(bind_fixed_probe_approval(&data, PID, Path::new(EXECUTABLE)).is_err());
    }
}
