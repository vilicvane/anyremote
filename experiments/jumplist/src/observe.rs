//! Process-local observation of our fixture's retained Shell COM object.
//! No Explorer patching, remote injection, unload, or production hook API.
use crate::{record, snapshot};
use std::{
    ffi::c_void,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        System::Memory::*,
        UI::Shell::{Common::*, *},
    },
    core::{GUID, HRESULT, Interface, PCWSTR},
};
static APP: AtomicUsize = AtomicUsize::new(0);
static BEGIN: AtomicUsize = AtomicUsize::new(0);
static CATEGORY: AtomicUsize = AtomicUsize::new(0);
static KNOWN: AtomicUsize = AtomicUsize::new(0);
static TASKS: AtomicUsize = AtomicUsize::new(0);
static COMMIT: AtomicUsize = AtomicUsize::new(0);
static ABORT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn app(this: *mut c_void, name: PCWSTR) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT =
            std::mem::transmute(APP.load(Ordering::Acquire));
        let value = name.to_string().ok();
        let hr = f(this, name);
        record(
            serde_json::json!({"kind":"set_app_id","this":this as usize,"app_id":value,"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn begin(
    this: *mut c_void,
    slots: *mut u32,
    iid: *const GUID,
    result: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(
            *mut c_void,
            *mut u32,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(BEGIN.load(Ordering::Acquire));
        let hr = f(this, slots, iid, result);
        record(serde_json::json!({"kind":"begin","this":this as usize,"hr":hr.0}));
        hr
    }
}
unsafe fn items(raw: *mut c_void) -> serde_json::Value {
    unsafe {
        let array = IObjectArray::from_raw_borrowed(&raw).expect("valid fixture array");
        match snapshot(array) {
            Ok(items) => serde_json::json!({"items":items}),
            Err(e) => serde_json::json!({"capture_error":e.to_string()}),
        }
    }
}
unsafe extern "system" fn category(this: *mut c_void, name: PCWSTR, array: *mut c_void) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT =
            std::mem::transmute(CATEGORY.load(Ordering::Acquire));
        let value = items(array);
        let title = name.to_string().ok();
        let hr = f(this, name, array);
        record(
            serde_json::json!({"kind":"category","this":this as usize,"title":title,"captured":value,"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn tasks(this: *mut c_void, array: *mut c_void) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT =
            std::mem::transmute(TASKS.load(Ordering::Acquire));
        let value = items(array);
        let hr = f(this, array);
        record(serde_json::json!({"kind":"tasks","this":this as usize,"captured":value,"hr":hr.0}));
        hr
    }
}
unsafe extern "system" fn known(this: *mut c_void, value: KNOWNDESTCATEGORY) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void, KNOWNDESTCATEGORY) -> HRESULT =
            std::mem::transmute(KNOWN.load(Ordering::Acquire));
        let hr = f(this, value);
        record(
            serde_json::json!({"kind":"known","this":this as usize,"category":value.0,"hr":hr.0}),
        );
        hr
    }
}
unsafe extern "system" fn commit(this: *mut c_void) -> HRESULT {
    unsafe { finish(this, "commit", &COMMIT) }
}
unsafe extern "system" fn abort(this: *mut c_void) -> HRESULT {
    unsafe { finish(this, "abort", &ABORT) }
}
unsafe fn finish(this: *mut c_void, kind: &str, saved: &AtomicUsize) -> HRESULT {
    unsafe {
        let f: unsafe extern "system" fn(*mut c_void) -> HRESULT =
            std::mem::transmute(saved.load(Ordering::Acquire));
        let hr = f(this);
        record(serde_json::json!({"kind":kind,"this":this as usize,"hr":hr.0}));
        hr
    }
}
unsafe fn replace(slot: *const usize, value: usize, saved: &AtomicUsize) -> anyhow::Result<()> {
    unsafe {
        let mut old = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), PAGE_READWRITE, &mut old)?;
        let atomic = &*slot.cast::<AtomicUsize>();
        saved.store(atomic.load(Ordering::Acquire), Ordering::Release);
        atomic.store(value, Ordering::Release);
        let mut ignored = PAGE_PROTECTION_FLAGS::default();
        VirtualProtect(slot.cast(), size_of::<usize>(), old, &mut ignored)?;
        Ok(())
    }
}
pub unsafe fn install(object: &ICustomDestinationList) -> anyhow::Result<()> {
    unsafe {
        let table = object.vtable();
        replace(
            std::ptr::addr_of!(table.SetAppID).cast(),
            app as *const () as usize,
            &APP,
        )?;
        replace(
            std::ptr::addr_of!(table.BeginList).cast(),
            begin as *const () as usize,
            &BEGIN,
        )?;
        replace(
            std::ptr::addr_of!(table.AppendCategory).cast(),
            category as *const () as usize,
            &CATEGORY,
        )?;
        replace(
            std::ptr::addr_of!(table.AddUserTasks).cast(),
            tasks as *const () as usize,
            &TASKS,
        )?;
        replace(
            std::ptr::addr_of!(table.AppendKnownCategory).cast(),
            known as *const () as usize,
            &KNOWN,
        )?;
        replace(
            std::ptr::addr_of!(table.CommitList).cast(),
            commit as *const () as usize,
            &COMMIT,
        )?;
        replace(
            std::ptr::addr_of!(table.AbortList).cast(),
            abort as *const () as usize,
            &ABORT,
        )?;
        Ok(())
    }
}
