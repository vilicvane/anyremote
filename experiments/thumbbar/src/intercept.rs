//! Test-only shared COM-vtable interception inside our own fixture.
//! The module is pinned until process exit: unloading patched code is unsafe.
use crate::{images, log, model::Button};
use std::{
    ffi::c_void,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::*, Memory::*},
        UI::{Controls::HIMAGELIST, Shell::*, WindowsAndMessaging::*},
    },
    core::{HRESULT, Interface, PCWSTR, w},
};

type ButtonsFn = unsafe extern "system" fn(*mut c_void, HWND, u32, *const THUMBBUTTON) -> HRESULT;
type ListFn = unsafe extern "system" fn(*mut c_void, HWND, HIMAGELIST) -> HRESULT;
type ProgressStateFn = unsafe extern "system" fn(*mut c_void, HWND, TBPFLAG) -> HRESULT;
type ProgressValueFn = unsafe extern "system" fn(*mut c_void, HWND, u64, u64) -> HRESULT;
static ADD: AtomicUsize = AtomicUsize::new(0);
static UPDATE: AtomicUsize = AtomicUsize::new(0);
static LIST: AtomicUsize = AtomicUsize::new(0);
static PROGRESS_STATE: AtomicUsize = AtomicUsize::new(0);
static PROGRESS_VALUE: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

unsafe fn snapshot(count: u32, values: *const THUMBBUTTON) -> anyhow::Result<Vec<Button>> {
    anyhow::ensure!(
        count <= 7 && (count == 0 || !values.is_null()),
        "invalid button count/pointer"
    );
    if count == 0 {
        return Ok(Vec::new());
    }
    unsafe {
        std::slice::from_raw_parts(values, count as usize)
            .iter()
            .map(|b| {
                Ok(Button {
                    id: b.iId,
                    mask: b.dwMask.0,
                    flags: b.dwMask.contains(THB_FLAGS).then_some(b.dwFlags.0),
                    tip: b
                        .dwMask
                        .contains(THB_TOOLTIP)
                        .then(|| b.szTip.iter().copied().take_while(|c| *c != 0).collect()),
                    bitmap: b.dwMask.contains(THB_BITMAP).then_some(b.iBitmap),
                    icon: if b.dwMask.contains(THB_ICON) && !b.hIcon.is_invalid() {
                        Some(images::copy_icon(b.hIcon)?)
                    } else {
                        None
                    },
                })
            })
            .collect()
    }
}

unsafe fn buttons_call(
    kind: &str,
    original: &AtomicUsize,
    this: *mut c_void,
    hwnd: HWND,
    count: u32,
    values: *const THUMBBUTTON,
) -> HRESULT {
    unsafe {
        let saved = snapshot(count, values);
        let original: ButtonsFn = std::mem::transmute(original.load(Ordering::Acquire));
        let hr = original(this, hwnd, count, values);
        log(
            serde_json::json!({"kind":kind,"hwnd":hwnd.0 as usize,"hr":hr.0,
            "buttons": saved.as_ref().ok(), "error": saved.as_ref().err().map(ToString::to_string)}),
        );
        hr
    }
}

unsafe extern "system" fn add(
    this: *mut c_void,
    hwnd: HWND,
    count: u32,
    values: *const THUMBBUTTON,
) -> HRESULT {
    unsafe { buttons_call("add", &ADD, this, hwnd, count, values) }
}

unsafe extern "system" fn update(
    this: *mut c_void,
    hwnd: HWND,
    count: u32,
    values: *const THUMBBUTTON,
) -> HRESULT {
    unsafe { buttons_call("update", &UPDATE, this, hwnd, count, values) }
}

unsafe extern "system" fn set_list(this: *mut c_void, hwnd: HWND, list: HIMAGELIST) -> HRESULT {
    unsafe {
        let saved = images::copy_list(list);
        let original: ListFn = std::mem::transmute(LIST.load(Ordering::Acquire));
        let hr = original(this, hwnd, list);
        log(
            serde_json::json!({"kind":"list","hwnd":hwnd.0 as usize,"hr":hr.0,
            "images":saved.as_ref().ok(),"error":saved.as_ref().err().map(ToString::to_string)}),
        );
        hr
    }
}

unsafe extern "system" fn progress_state(this: *mut c_void, hwnd: HWND, flag: TBPFLAG) -> HRESULT {
    unsafe {
        let original: ProgressStateFn = std::mem::transmute(PROGRESS_STATE.load(Ordering::Acquire));
        let hr = original(this, hwnd, flag);
        log(
            serde_json::json!({"kind":"progress_state","hwnd":hwnd.0 as usize,"flag":flag.0,"hr":hr.0}),
        );
        hr
    }
}

unsafe extern "system" fn progress_value(
    this: *mut c_void,
    hwnd: HWND,
    completed: u64,
    total: u64,
) -> HRESULT {
    unsafe {
        let original: ProgressValueFn = std::mem::transmute(PROGRESS_VALUE.load(Ordering::Acquire));
        let hr = original(this, hwnd, completed, total);
        log(
            serde_json::json!({"kind":"progress_value","hwnd":hwnd.0 as usize,
            "completed":completed.to_string(),"total":total.to_string(),"hr":hr.0}),
        );
        hr
    }
}

unsafe fn replace(
    slot: *const usize,
    replacement: usize,
    saved: &AtomicUsize,
) -> anyhow::Result<()> {
    unsafe {
        let mut old = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), PAGE_READWRITE, &mut old)?;
        let atomic = &*slot.cast::<AtomicUsize>();
        saved.store(atomic.load(Ordering::Acquire), Ordering::Release);
        atomic.store(replacement, Ordering::Release);
        let mut ignored = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), old, &mut ignored)?;
        Ok(())
    }
}

unsafe fn install() -> anyhow::Result<()> {
    unsafe {
        // Refuse unrelated executables even if someone loads this lab DLL.
        let exe = std::env::current_exe()?;
        anyhow::ensure!(
            exe.file_name().is_some_and(|s| s == "thumbbar-fixture.exe"),
            "owned fixture only"
        );
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(thumbbar_hook as *const u16),
            &mut module,
        )?;
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let table = taskbar.vtable();
        log(serde_json::json!({"kind":"install","vtable":table as *const _ as usize}));
        replace(
            std::ptr::addr_of!(table.ThumbBarAddButtons).cast(),
            add as *const () as usize,
            &ADD,
        )?;
        replace(
            std::ptr::addr_of!(table.ThumbBarUpdateButtons).cast(),
            update as *const () as usize,
            &UPDATE,
        )?;
        replace(
            std::ptr::addr_of!(table.ThumbBarSetImageList).cast(),
            set_list as *const () as usize,
            &LIST,
        )?;
        replace(
            std::ptr::addr_of!(table.SetProgressState).cast(),
            progress_state as *const () as usize,
            &PROGRESS_STATE,
        )?;
        replace(
            std::ptr::addr_of!(table.SetProgressValue).cast(),
            progress_value as *const () as usize,
            &PROGRESS_VALUE,
        )?;
        Ok(())
    }
}

/// Only a thread-scoped WH_CALLWNDPROC bootstrap; no DllMain work or global hook.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn thumbbar_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let message = &*(lparam.0 as *const CWPSTRUCT);
            if message.message == RegisterWindowMessageW(w!("AnyRemote.ThumbbarProbe.Install")) {
                let result = INSTALLED.get_or_init(|| install().map_err(|e| e.to_string()));
                log(
                    serde_json::json!({"kind":"installed","ok":result.is_ok(),"error":result.as_ref().err()}),
                );
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}
