#![windows_subsystem = "windows"]
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::{
    Win32::{
        Foundation::*,
        System::Com::*,
        UI::{Accessibility::*, WindowsAndMessaging::*},
    },
    core::*,
};

static SHOWN: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn shown(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    unsafe {
        if class(hwnd).contains("Popup") || class(hwnd).contains("Thumbnail") {
            SHOWN.store(true, Ordering::Release);
        }
    }
}

unsafe fn class(hwnd: HWND) -> String {
    let mut buffer = [0; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..n as usize])
}

unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
    unsafe {
        (&mut *(data.0 as *mut Vec<HWND>)).push(hwnd);
    }
    TRUE
}

unsafe fn walk(
    element: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    depth: usize,
    rows: &mut Vec<Value>,
) -> Result<()> {
    unsafe {
        if depth > 16 || rows.len() > 1500 {
            return Ok(());
        }
        let rect = element.CurrentBoundingRectangle()?;
        let range = element
            .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            .ok();
        let value = element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok();
        rows.push(json!({"name":element.CurrentName()?.to_string(),"class":element.CurrentClassName()?.to_string(),
            "automation_id":element.CurrentAutomationId()?.to_string(),"enabled":element.CurrentIsEnabled()?.as_bool(),
            "offscreen":element.CurrentIsOffscreen()?.as_bool(),"hwnd":element.CurrentNativeWindowHandle()?.0 as usize,
            "invoke":element.GetCurrentPattern(UIA_InvokePatternId).is_ok(),"rect":[rect.left,rect.top,rect.right,rect.bottom],"depth":depth,
            "help":element.CurrentHelpText().ok().map(|s|s.to_string()),"item_status":element.CurrentItemStatus().ok().map(|s|s.to_string()),
            "range":range.and_then(|r|Some(json!({"value":r.CurrentValue().ok()?,"min":r.CurrentMinimum().ok()?,"max":r.CurrentMaximum().ok()?}))),
            "value":value.and_then(|v|v.CurrentValue().ok()).map(|s|s.to_string())}));
        let mut child = walker.GetFirstChildElement(element);
        while let Ok(c) = child {
            let _ = walk(&c, walker, depth + 1, rows);
            child = walker.GetNextSiblingElement(&c);
        }
        Ok(())
    }
}

unsafe fn snapshot(uia: &IUIAutomation, pid: u32) -> Result<(Vec<Value>, Vec<Value>)> {
    unsafe {
        let mut handles = Vec::<HWND>::new();
        EnumWindows(
            Some(collect),
            LPARAM((&mut handles as *mut Vec<HWND>) as isize),
        )?;
        for top in handles.clone() {
            let mut owner = 0;
            GetWindowThreadProcessId(top, Some(&mut owner));
            if owner == pid {
                let _ = EnumChildWindows(
                    Some(top),
                    Some(collect),
                    LPARAM((&mut handles as *mut Vec<HWND>) as isize),
                );
            }
        }
        let walker = uia.RawViewWalker()?;
        let mut rows = Vec::new();
        let mut native = Vec::new();
        for hwnd in handles {
            let mut owner = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            if !IsWindowVisible(hwnd).as_bool() {
                continue;
            }
            native.push(json!({"hwnd":hwnd.0 as usize,"class":class(hwnd),"pid":owner}));
            if let Ok(element) = uia.ElementFromHandle(hwnd) {
                let _ = walk(&element, &walker, 0, &mut rows);
            }
        }
        Ok((rows, native))
    }
}

fn probe(invoke: bool, snapshot_only: bool) -> Result<Value> {
    ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let mut pid = 0;
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid));
        ensure!(pid != 0, "no shell");
        let (before, _) = snapshot(&uia, pid)?;
        if snapshot_only {
            return Ok(json!({"rows":before}));
        }
        let target = before
            .iter()
            .filter(|b| {
                b["name"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("thumbbar-fixture")
                    && !b["offscreen"].as_bool().unwrap_or(true)
            })
            .min_by_key(|b| b["rect"][0].as_i64())
            .ok_or_else(|| anyhow::anyhow!("no fixture taskbar button"))?;
        let rect: Vec<i32> = target["rect"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_i64().unwrap() as i32)
            .collect();
        let hook = SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(shown),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        ensure!(!hook.is_invalid(), "SetWinEventHook");
        // Move out and back so a previously stationary cursor gets a real transition.
        SetCursorPos(10, 10)?;
        SetCursorPos((rect[0] + rect[2]) / 2, (rect[1] + rect[3]) / 2)?;
        let condition = uia.CreatePropertyCondition(
            UIA_AutomationIdPropertyId,
            &VARIANT::from(target["automation_id"].as_str().unwrap()),
        )?;
        let matches = uia
            .GetRootElement()?
            .FindAll(TreeScope_Descendants, &condition)?;
        for i in 0..matches.Length()? {
            let button = matches.GetElement(i)?;
            if button.CurrentBoundingRectangle()?.left == rect[0] {
                button.SetFocus()?;
                break;
            }
        }
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_UP,
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_UP,
                        dwFlags: KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            },
        ];
        ensure!(
            SendInput(&inputs, size_of::<INPUT>() as i32) == 2,
            "SendInput rejected"
        );
        let start = std::time::Instant::now();
        let (mut rows, mut native) = snapshot(&uia, pid)?;
        while !rows.iter().any(|r| {
            r["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("Play") || n.starts_with("Pause") || n == "Next")
        }) {
            let remaining = 10000_u128.saturating_sub(start.elapsed().as_millis());
            if remaining == 0 {
                break;
            }
            MsgWaitForMultipleObjectsEx(None, remaining as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            (rows, native) = snapshot(&uia, pid)?;
        }
        let _ = UnhookWinEvent(hook);
        let mut invoked = false;
        if invoke {
            // Search the same raw tree again; do not confuse UIA IDs with iId.
            for window in &native {
                if !window["class"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Popup")
                {
                    continue;
                }
                let element = uia.ElementFromHandle(anyremote_thumbbar_probe::hwnd(
                    window["hwnd"].as_u64().unwrap() as usize,
                ))?;
                let all = element.FindAll(TreeScope_Descendants, &uia.CreateTrueCondition()?)?;
                for i in 0..all.Length()? {
                    let child = all.GetElement(i)?;
                    if child.CurrentName()?.to_string().starts_with("Pause")
                        || child.CurrentName()?.to_string().starts_with("Play")
                    {
                        let pattern: IUIAutomationInvokePattern =
                            child.GetCurrentPatternAs(UIA_InvokePatternId)?;
                        pattern.Invoke()?;
                        invoked = true;
                        break;
                    }
                }
            }
        }
        Ok(
            json!({"shown":SHOWN.load(Ordering::Acquire),"before":before,"rows":rows,"native":native,"invoked":invoked}),
        )
    }
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let result = probe(
        args.iter().any(|a| a == "invoke"),
        args.iter().any(|a| a == "snapshot-only"),
    )
    .unwrap_or_else(|e| json!({"error":e.to_string()}));
    std::fs::write(&args[1], serde_json::to_vec_pretty(&result).unwrap()).unwrap();
}
