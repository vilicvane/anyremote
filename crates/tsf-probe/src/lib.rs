//! Read-only, on-demand TSF probe for the dedicated VM. This is not a registered
//! input method. A thread-specific hook inspects the context that a TIP would
//! see, without changing the input profile, text, selection or composition.
pub mod ipc;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    mem::{ManuallyDrop, transmute},
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*, Variant::*},
        UI::{
            HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::GetFocus, TextServices::*,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, GUID, HRESULT, Interface, implement, s, w},
};

pub fn message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("AnyRemote.TsfProbe.ReadOnly.v1")) }
}
fn error(e: windows::core::Error) -> Value {
    json!({"hresult":format!("0x{:08x}",e.code().0 as u32),"error":e.message()})
}
fn rect(r: RECT) -> Value {
    json!([r.left, r.top, r.right, r.bottom])
}
unsafe fn geometry(view: &ITfContextView, range: &ITfRange, cookie: u32) -> Value {
    unsafe {
        let mut r = RECT::default();
        let mut clipped = BOOL(0);
        match view.GetTextExt(cookie, range, &mut r, &mut clipped) {
            Ok(()) => json!({"rect":rect(r),"clipped":clipped.as_bool()}),
            Err(e) => error(e),
        }
    }
}
unsafe fn property(context: &ITfContext, range: &ITfRange, cookie: u32, guid: &GUID) -> Value {
    unsafe {
        let mut property: Option<ITfReadOnlyProperty> = None;
        let hr = (context.vtable().GetAppProperty)(
            context.as_raw(),
            guid,
            (&mut property as *mut Option<ITfReadOnlyProperty>).cast(),
        );
        if let Err(e) = hr.ok() {
            return error(e);
        }
        let Some(property) = property else {
            return json!({"supported":false,"reason":"application property unavailable"});
        };
        match property.GetValue(cookie, range) {
            Err(e) => error(e),
            Ok(mut v) => {
                let raw = &v.Anonymous.Anonymous;
                let value = match raw.vt {
                    VT_EMPTY => json!({"supported":false,"variant":"empty"}),
                    VT_BSTR => json!({"supported":true,"value":raw.Anonymous.bstrVal.to_string()}),
                    VT_I4 => json!({"supported":true,"value":raw.Anonymous.lVal}),
                    VT_R8 => json!({"supported":true,"value":raw.Anonymous.dblVal}),
                    VT_BOOL => json!({"supported":true,"value":raw.Anonymous.boolVal.as_bool()}),
                    _ => json!({"variant_type":raw.vt.0}),
                };
                let _ = VariantClear(&mut v);
                value
            }
        }
    }
}
unsafe fn read_context(
    context: &ITfContext,
    cookie: u32,
    include_text: bool,
) -> windows::core::Result<Value> {
    unsafe {
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0;
        let selected =
            context.GetSelection(cookie, TF_DEFAULT_SELECTION, &mut selection, &mut fetched);
        let range = ManuallyDrop::take(&mut selection[0].range);
        selected?;
        let Some(range) = range.filter(|_| fetched == 1) else {
            return Ok(json!({"selection_available":false}));
        };
        let view = context.GetActiveView()?;
        let acp = range
            .cast::<ITfRangeACP>()
            .and_then(|r| {
                let mut start = 0;
                let mut length = 0;
                r.GetExtent(&mut start, &mut length)?;
                Ok(json!({"start":start,"length":length}))
            })
            .unwrap_or_else(error);
        let start = range.Clone()?;
        start.Collapse(cookie, TF_ANCHOR_START)?;
        let end = range.Clone()?;
        end.Collapse(cookie, TF_ANCHOR_END)?;
        let mut result = json!({
            "selection_available":true,"selection_acp":acp,
            "active_end":selection[0].style.ase.0,"interim":selection[0].style.fInterimChar.as_bool(),
            "selection_layout":geometry(&view,&range,cookie),
            "start_layout":geometry(&view,&start,cookie),"end_layout":geometry(&view,&end,cookie),
            "screen_extent":view.GetScreenExt().map(rect).unwrap_or_else(error),
            "view_hwnd":view.GetWnd().map(|h|h.0 as u64).ok(),
            "font_face":property(context,&range,cookie,&TSATTRID_Font_FaceName),
            "font_size_points":property(context,&range,cookie,&TSATTRID_Font_SizePts),
            "font_weight":property(context,&range,cookie,&TSATTRID_Font_Style_Weight),
        });
        // Explicit opt-in for synthetic test text only. Read a bounded surrounding
        // range; never assume this is the APP's complete document.
        if include_text {
            let around = start.Clone()?;
            let mut shifted = 0;
            around.ShiftStart(cookie, -64, &mut shifted, std::ptr::null())?;
            around.ShiftEnd(cookie, 128, &mut shifted, std::ptr::null())?;
            let mut text = [0u16; 192];
            let mut count = 0;
            result["surrounding_text"] = match around.GetText(cookie, 0, &mut text, &mut count) {
                Ok(()) if count as usize <= text.len() => {
                    json!(String::from_utf16_lossy(&text[..count as usize]))
                }
                Ok(()) => json!({"error":"provider returned excessive text length"}),
                Err(e) => error(e),
            };
        }
        Ok(result)
    }
}

#[implement(ITfEditSession)]
struct ReadSession {
    context: ITfContext,
    include_text: bool,
    result: Rc<RefCell<Option<Value>>>,
}
impl ITfEditSession_Impl for ReadSession_Impl {
    fn DoEditSession(&self, cookie: u32) -> windows::core::Result<()> {
        let value =
            unsafe { read_context(&self.context, cookie, self.include_text) }.unwrap_or_else(error);
        *self.result.borrow_mut() = Some(value);
        Ok(())
    }
}

unsafe fn snapshot(hwnd: HWND, include_text: bool) -> Value {
    unsafe {
        let mut result = json!({"pid":GetCurrentProcessId(),"tid":GetCurrentThreadId(),
            "hwnd":hwnd.0 as u64,"focus_hwnd":GetFocus().0 as u64,"foreground_hwnd":GetForegroundWindow().0 as u64,"dpi":GetDpiForWindow(hwnd),
            "registered_tip":false,"read_only":true});
        // TF_GetThreadMgr is dynamically exported. Preserve the APP's manager:
        // do not create an empty replacement when no TSF context exists.
        let module = match LoadLibraryExW(w!("msctf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
            Ok(m) => m,
            Err(e) => {
                result["manager_error"] = error(e);
                return result;
            }
        };
        let capture = (|| -> windows::core::Result<()> {
            let p = GetProcAddress(module, s!("TF_GetThreadMgr"))
                .ok_or_else(windows::core::Error::from_thread)?;
            let get: unsafe extern "system" fn(*mut Option<ITfThreadMgr>) -> HRESULT = transmute(p);
            let mut manager = None;
            get(&mut manager).ok()?;
            let Some(manager) = manager else {
                result["manager_available"] = json!(false);
                return Ok(());
            };
            result["manager_available"] = json!(true);
            // These COM methods may succeed with a null interface. The typed
            // windows-rs convenience methods turn that into an S_OK Error.
            let mut document: Option<ITfDocumentMgr> = None;
            (manager.vtable().GetFocus)(
                manager.as_raw(),
                (&mut document as *mut Option<ITfDocumentMgr>).cast(),
            )
            .ok()?;
            result["document_available"] = json!(document.is_some());
            let Some(document) = document else {
                return Ok(());
            };
            let mut context: Option<ITfContext> = None;
            (document.vtable().GetTop)(
                document.as_raw(),
                (&mut context as *mut Option<ITfContext>).cast(),
            )
            .ok()?;
            result["context_available"] = json!(context.is_some());
            let Some(context) = context else {
                return Ok(());
            };
            let status = context.GetStatus()?;
            result["dynamic_flags"] = json!(status.dwDynamicFlags);
            result["static_flags"] = json!(status.dwStaticFlags);
            let client = manager.Activate()?;
            let value = Rc::new(RefCell::new(None));
            let session: ITfEditSession = ReadSession {
                context: context.clone(),
                include_text,
                result: value.clone(),
            }
            .into();
            // Synchronous-only makes this one-shot probe's lifetime bounded. A
            // production TIP must instead handle asynchronous grants/events.
            let requested = context.RequestEditSession(client, &session, TF_ES_SYNC | TF_ES_READ);
            let deactivated = manager.Deactivate();
            result["deactivate"] = json!(deactivated.is_ok());
            result["edit_session"] = match requested {
                Ok(hr) => json!({"hresult":format!("0x{:08x}",hr.0 as u32),"success":hr.is_ok()}),
                Err(e) => error(e),
            };
            result["context"] = value.borrow_mut().take().unwrap_or(Value::Null);
            Ok(())
        })();
        if let Err(e) = capture {
            result["query_error"] = error(e)
        }
        let _ = FreeLibrary(module);
        result
    }
}

/// # Safety
/// Only Windows may call this WH_CALLWNDPROC callback on the selected thread.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AnyRemoteTsfProbeHook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && lp.0 != 0 && std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB")
        {
            let c = &*(lp.0 as *const CWPSTRUCT);
            if c.message == message()
                && let Ok(mapping) =
                    ipc::Mapping::open(&ipc::Mapping::name(c.wParam.0 as u32, c.lParam.0 as u64))
                && let Ok(text) = mapping.validate(GetCurrentProcessId(), GetCurrentThreadId())
            {
                let result = std::panic::catch_unwind(|| snapshot(c.hwnd, text))
                    .unwrap_or_else(|_| json!({"error":"TSF probe panicked"}));
                let _ = mapping.write(&result);
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
