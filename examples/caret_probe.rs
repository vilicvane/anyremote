//! Read-only native/MSAA/UIA caret diagnostics in the dedicated lab VM.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::ClientToScreen,
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Ole::{SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound},
            Variant::VARIANT,
        },
        UI::{Accessibility::*, HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, Interface},
};

fn accessible(hwnd: HWND) -> Result<Value> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        AccessibleObjectFromWindow(hwnd, OBJID_CARET.0 as u32, &IAccessible::IID, &mut raw)?;
        let object = IAccessible::from_raw(raw);
        let mut rect = [0i32; 4];
        object.accLocation(
            &mut rect[0],
            &mut rect[1],
            &mut rect[2],
            &mut rect[3],
            &VARIANT::from(0i32),
        )?;
        let state = object.get_accState(&VARIANT::from(0i32))?;
        Ok(
            json!({"rect":rect,"state_type":state.vt().0,"state":state.Anonymous.Anonymous.Anonymous.lVal}),
        )
    }
}

fn uia() -> Result<Value> {
    unsafe {
        let a: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        a.SetConnectionTimeout(1000)?;
        a.SetTransactionTimeout(1000)?;
        let e = a.GetFocusedElement()?;
        let mut path = vec![];
        let mut ancestor = e.clone();
        let walker = a.RawViewWalker()?;
        for _ in 0..24 {
            path.push(json!({"hwnd":ancestor.CurrentNativeWindowHandle()?.0 as usize,
                "pid":ancestor.CurrentProcessId()?,"class":ancestor.CurrentClassName()?.to_string(),
                "type":ancestor.CurrentControlType()?.0,"focused":ancestor.CurrentHasKeyboardFocus()?.as_bool()}));
            match walker.GetParentElement(&ancestor) {
                Ok(parent) => ancestor = parent,
                Err(_) => break,
            }
        }
        let range = (|| -> Result<Value> {
            let p = e.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id)?;
            let mut active = BOOL(0);
            let r = p.GetCaretRange(&mut active)?;
            let rects = r.GetBoundingRectangles()?;
            let result = (|| -> Result<Value> {
                let first = SafeArrayGetLBound(rects, 1)?;
                let last = SafeArrayGetUBound(rects, 1)?;
                ensure!(last - first < 64, "too many rectangles");
                let mut values = vec![];
                for i in first..=last {
                    let mut n = 0.0f64;
                    SafeArrayGetElement(rects, &i, (&mut n as *mut f64).cast())?;
                    values.push(n);
                }
                Ok(json!({"active":active.as_bool(),"rectangles":values}))
            })();
            let _ = SafeArrayDestroy(rects);
            result
        })();
        Ok(
            json!({"ancestors":path,"caret_range":range.unwrap_or_else(|e|json!({"error":format!("{e:#}")}))}),
        )
    }
}

fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let target = GetForegroundWindow();
        let mut pid = 0;
        let tid = GetWindowThreadProcessId(target, Some(&mut pid));
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(tid, &mut info)?;
        let mut origin = POINT::default();
        let _ = ClientToScreen(target, &mut origin);
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"pid":pid,"target":target.0 as usize,
            "focus":info.hwndFocus.0 as usize,"native_caret_owner":info.hwndCaret.0 as usize,
            "native_caret":[info.rcCaret.left,info.rcCaret.top,info.rcCaret.right,info.rcCaret.bottom],
            "client_origin":[origin.x,origin.y],"dpi":GetDpiForWindow(target),
            "msaa_target":accessible(target).unwrap_or_else(|e|json!({"error":format!("{e:#}")})),
            "msaa_focus":accessible(info.hwndFocus).unwrap_or_else(|e|json!({"error":format!("{e:#}")})),
            "uia":uia().unwrap_or_else(|e|json!({"error":format!("{e:#}")}))}))?
        );
    }
    Ok(())
}
