//! COM lifecycle and ABI for the exact-session provider.
//!
//! All interface pointers use the SDK vtable types. Raw entry points are needed
//! because the generated implementation helpers cannot clear failed out-params.
//! As with normal COM, non-null pointers supplied by the caller must be valid.

#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{OsString, c_void};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY,
    E_POINTER, E_UNEXPECTED, HINSTANCE, HLOCAL, HMODULE, LocalFree, S_FALSE, S_OK,
};
use windows::Win32::Security::{
    Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
    PSECURITY_DESCRIPTOR,
};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, CoTaskMemFree, IClassFactory, IClassFactory_Vtbl,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::RemoteDesktop::{
    IWRdsProtocolListener, IWRdsProtocolListener_Vtbl, IWRdsProtocolManager,
    IWRdsProtocolManager_Vtbl, WRDS_LISTENER_SETTING_LEVEL, WRDS_LISTENER_SETTING_LEVEL_1,
    WRDS_LISTENER_SETTINGS, WRDS_SETTINGS, WTS_SERVICE_STATE, WTS_SESSION_ID,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR};

const CLSID_ANYREMOTE_PROVIDER: GUID = GUID::from_u128(0x0a735592_0a79_45e3_a0b0_f8cced661197);

const MAX_LOG_BYTES: u64 = 1_048_576;
const MAX_LOG_EVENTS: u64 = 4096;
const MAX_RECORD_BYTES: usize = 512;

static MODULE: AtomicUsize = AtomicUsize::new(0);
static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static SERVER_LOCKS: AtomicUsize = AtomicUsize::new(0);
static NEXT_OBJECT_ID: AtomicU64 = AtomicU64::new(1);
static LOG_EVENTS: Mutex<u64> = Mutex::new(0);
static LOG_FILE: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
#[cfg(test)]
static TEST_OBJECT_LOCK: Mutex<()> = Mutex::new(());
#[path = "connection.rs"]
mod connection;
#[path = "control.rs"]
mod control;

#[derive(Serialize)]
struct Event<'a> {
    callback: &'a str,
    object_id: u64,
    pid: u32,
    unix_ms: u64,
    session_id: Option<u32>,
    value: Option<i64>,
}

fn module_directory() -> Option<PathBuf> {
    let module = MODULE.load(Ordering::Relaxed);
    if module == 0 {
        return None;
    }
    let mut path = vec![0u16; 32_768];
    // DllMain stores this module's handle, never the process executable handle.
    // SAFETY: The DLL handle comes from DllMain and the output UTF-16 buffer is writable.
    let len = unsafe { GetModuleFileNameW(Some(HMODULE(module as *mut c_void)), &mut path) };
    if len == 0 || len as usize >= path.len() {
        return None;
    }
    let mut path = PathBuf::from(OsString::from_wide(&path[..len as usize]));
    path.pop();
    Some(path)
}

fn module_log_path() -> Option<PathBuf> {
    let mut path = module_directory()?;
    // The installer owns directory creation and grants write access only here.
    path.push("logs");
    // SAFETY: GetCurrentProcessId takes no pointers or owned resources.
    path.push(format!("provider-events-{}.jsonl", unsafe {
        GetCurrentProcessId()
    }));
    Some(path)
}

fn record_fits(existing_bytes: u64, record_bytes: usize, events: u64) -> bool {
    events < MAX_LOG_EVENTS
        && record_bytes <= MAX_RECORD_BYTES
        && existing_bytes
            .checked_add(record_bytes as u64)
            .is_some_and(|total| total <= MAX_LOG_BYTES)
}

fn log_event(callback: &str, object_id: u64, session_id: Option<u32>, value: Option<i64>) {
    // Logging must not propagate a panic or alter the callback's HRESULT.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(mut events) = LOG_EVENTS.try_lock() else {
            return;
        };
        if *events >= MAX_LOG_EVENTS {
            return;
        }
        let event = Event {
            callback,
            object_id,
            // SAFETY: GetCurrentProcessId takes no pointers or owned resources.
            pid: unsafe { GetCurrentProcessId() },
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|v| v.as_millis().min(u64::MAX as u128) as u64)
                .unwrap_or_default(),
            session_id,
            value,
        };
        let Ok(mut data) = serde_json::to_vec(&event) else {
            return;
        };
        data.push(b'\n');
        // Retain the service-opened handle: connection callbacks may run under
        // RPC impersonation and cannot reopen the service-owned log directory.
        let Some(mut file) = LOG_FILE
            .get_or_init(|| {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(module_log_path()?)
                    .ok()
            })
            .as_ref()
        else {
            return;
        };
        let Ok(metadata) = file.metadata() else {
            return;
        };
        if !record_fits(metadata.len(), data.len(), *events) {
            return;
        }
        // Count attempted writes as well, so a failing destination is bounded.
        *events += 1;
        let _ = file.write_all(&data);
    }));
}

fn boundary(f: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(E_UNEXPECTED)
}

#[repr(C)]
struct Header {
    vtable: *const c_void,
    references: AtomicU32,
    id: u64,
}

impl Header {
    fn new(vtable: *const c_void) -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self {
            vtable,
            references: AtomicU32::new(1),
            id: NEXT_OBJECT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Drop for Header {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// # Safety
/// Implementors must be repr(C), with Header as their first field, and must be
/// allocated as Box<Self>. Every published reference owns a COM reference.
unsafe trait ComObject {
    const IID: GUID;
}

unsafe extern "system" fn query_interface<T: ComObject>(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    boundary(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        let iid = unsafe { *iid };
        if iid != IUnknown::IID && iid != T::IID {
            return E_NOINTERFACE;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe {
            add_ref(this);
            out.write(this);
        }
        S_OK
    })
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: ComObject guarantees the Header prefix; the last owned reference alone reconstructs the original Box.
    let header = unsafe { &*this.cast::<Header>() };
    // Saturating at MAX intentionally leaks instead of wrapping a live refcount.
    #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
    header
        .references
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map(|old| old + 1)
        .unwrap_or(u32::MAX)
}

unsafe extern "system" fn release<T: ComObject>(this: *mut c_void) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        if this.is_null() {
            return 0;
        }
        // SAFETY: ComObject guarantees the Header prefix; the last owned reference alone reconstructs the original Box.
        let header = unsafe { &*this.cast::<Header>() };
        #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
        let previous = header
            .references
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n != u32::MAX).then(|| n.checked_sub(1)).flatten()
            });
        match previous {
            Ok(1) => {
                // SAFETY: ComObject guarantees the Header prefix; the last owned reference alone reconstructs the original Box.
                unsafe { drop(Box::from_raw(this.cast::<T>())) };
                0
            }
            Ok(n) => n - 1,
            Err(n) => n,
        }
    }))
    .unwrap_or(0)
}

const fn unknown_vtable<T: ComObject>() -> IUnknown_Vtbl {
    IUnknown_Vtbl {
        QueryInterface: query_interface::<T>,
        AddRef: add_ref,
        Release: release::<T>,
    }
}

#[repr(C)]
struct Factory {
    header: Header,
}
// SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
unsafe impl ComObject for Factory {
    const IID: GUID = IClassFactory::IID;
}

static FACTORY_VTABLE: IClassFactory_Vtbl = IClassFactory_Vtbl {
    base__: unknown_vtable::<Factory>(),
    CreateInstance: create_instance,
    LockServer: lock_server,
};

unsafe extern "system" fn create_instance(
    this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    boundary(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        let service_lifetime = match connection::Lifetime::new() {
            Ok(lifetime) => lifetime,
            Err(error) => return error.code(),
        };
        let manager = Box::new(Manager {
            header: Header::new((&MANAGER_VTABLE as *const IWRdsProtocolManager_Vtbl).cast()),
            service_lifetime,
        });
        log_event("Manager.Created", manager.header.id, None, None);
        let raw = Box::into_raw(manager).cast();
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe {
            let result = query_interface::<Manager>(raw, iid, out);
            release::<Manager>(raw);
            result
        }
    })
}

fn update_server_locks(lock: bool) -> HRESULT {
    #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
    let result = SERVER_LOCKS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        if lock {
            n.checked_add(1)
        } else {
            n.checked_sub(1)
        }
    });
    if result.is_ok() { S_OK } else { E_UNEXPECTED }
}

unsafe extern "system" fn lock_server(this: *mut c_void, lock: BOOL) -> HRESULT {
    boundary(|| {
        if this.is_null() {
            return E_POINTER;
        }
        let result = update_server_locks(lock.as_bool());
        log_event(
            "Factory.LockServer",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(i64::from(lock.as_bool())),
        );
        result
    })
}

#[repr(C)]
struct Manager {
    header: Header,
    service_lifetime: std::sync::Arc<connection::Lifetime>,
}
// SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
unsafe impl ComObject for Manager {
    const IID: GUID = IWRdsProtocolManager::IID;
}

impl Drop for Manager {
    fn drop(&mut self) {
        let _ = self.service_lifetime.stop();
        log_event("Manager.Drop", self.header.id, None, None);
    }
}

static MANAGER_VTABLE: IWRdsProtocolManager_Vtbl = IWRdsProtocolManager_Vtbl {
    base__: unknown_vtable::<Manager>(),
    Initialize: initialize,
    CreateListener: create_listener,
    NotifyServiceStateChange: notify_service_state,
    NotifySessionOfServiceStart: notify_session_start,
    NotifySessionOfServiceStop: notify_session_stop,
    NotifySessionStateChange: notify_session_state,
    NotifySettingsChange: notify_settings,
    Uninitialize: uninitialize,
};

unsafe extern "system" fn initialize(
    this: *mut c_void,
    settings_interface: *mut c_void,
    settings: *const WRDS_SETTINGS,
) -> HRESULT {
    boundary(|| {
        if this.is_null() || settings_interface.is_null() || settings.is_null() {
            return E_POINTER;
        }
        log_event(
            "Manager.Initialize",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            None,
        );
        // We never inspect settings, credentials, or invoke the supplied interface.
        S_OK
    })
}

unsafe extern "system" fn create_listener(
    this: *mut c_void,
    name: PCWSTR,
    out: *mut *mut c_void,
) -> HRESULT {
    boundary(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || name.is_null() {
            return E_POINTER;
        }
        let lifetime = match connection::Lifetime::new() {
            Ok(lifetime) => lifetime,
            Err(error) => return error.code(),
        };
        // No caller string is read or logged; even an unterminated name is safe.
        let listener = Box::new(Listener {
            header: Header::new((&LISTENER_VTABLE as *const IWRdsProtocolListener_Vtbl).cast()),
            callback: Mutex::new(None),
            lifetime,
            // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
            service_lifetime: unsafe { &*this.cast::<Manager>() }.service_lifetime.clone(),
        });
        log_event(
            "Manager.CreateListener",
            // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(listener.header.id as i64),
        );
        log_event("Listener.Created", listener.header.id, None, None);
        // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
        unsafe { out.write(Box::into_raw(listener).cast()) };
        S_OK
    })
}

unsafe extern "system" fn notify_service_state(
    this: *mut c_void,
    state: *const WTS_SERVICE_STATE,
) -> HRESULT {
    boundary(|| {
        if this.is_null() || state.is_null() {
            return E_POINTER;
        }
        log_event(
            "Manager.NotifyServiceStateChange",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            Some(unsafe { (*state).RcmServiceState.0 } as i64),
        );
        // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
        if let Err(error) = unsafe { &*this.cast::<Manager>() }
            .service_lifetime
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            .update(unsafe { (*state).RcmServiceState })
        {
            return error.code();
        }
        S_OK
    })
}

fn session_event(
    this: *mut c_void,
    session: *const WTS_SESSION_ID,
    callback: &'static str,
    value: Option<i64>,
) -> HRESULT {
    boundary(|| {
        if this.is_null() || session.is_null() {
            return E_POINTER;
        }
        log_event(
            callback,
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            Some(unsafe { (*session).SessionId }),
            value,
        );
        S_OK
    })
}

unsafe extern "system" fn notify_session_start(
    this: *mut c_void,
    session: *const WTS_SESSION_ID,
) -> HRESULT {
    session_event(this, session, "Manager.NotifySessionOfServiceStart", None)
}
unsafe extern "system" fn notify_session_stop(
    this: *mut c_void,
    session: *const WTS_SESSION_ID,
) -> HRESULT {
    session_event(this, session, "Manager.NotifySessionOfServiceStop", None)
}
unsafe extern "system" fn notify_session_state(
    this: *mut c_void,
    session: *const WTS_SESSION_ID,
    event: u32,
) -> HRESULT {
    session_event(
        this,
        session,
        "Manager.NotifySessionStateChange",
        Some(event as i64),
    )
}
unsafe extern "system" fn notify_settings(
    this: *mut c_void,
    settings: *const WRDS_SETTINGS,
) -> HRESULT {
    boundary(|| {
        if this.is_null() || settings.is_null() {
            return E_POINTER;
        }
        log_event(
            "Manager.NotifySettingsChange",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            None,
        );
        S_OK
    })
}
unsafe extern "system" fn uninitialize(this: *mut c_void) -> HRESULT {
    boundary(|| {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM retains this manager through the callback. Signaling its
        // local event neither calls WTS/RDS nor joins an outbound worker.
        if let Err(error) = unsafe { &*this.cast::<Manager>() }.service_lifetime.stop() {
            return error.code();
        }
        log_event(
            "Manager.Uninitialize",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            None,
        );
        S_OK
    })
}

struct CallbackReference(NonNull<c_void>);

impl CallbackReference {
    unsafe fn retain(raw: *mut c_void) -> Option<Self> {
        let raw = NonNull::new(raw)?;
        // SAFETY: The caller supplies a valid IUnknown pointer; AddRef retains it for this wrapper.
        let vtable = unsafe { &**raw.as_ptr().cast::<*const IUnknown_Vtbl>() };
        // SAFETY: The caller supplies a valid IUnknown pointer; AddRef retains it for this wrapper.
        unsafe { (vtable.AddRef)(raw.as_ptr()) };
        Some(Self(raw))
    }
}

impl Drop for CallbackReference {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns its native allocation or retained COM reference and releases it exactly once.
        let vtable = unsafe { &**self.0.as_ptr().cast::<*const IUnknown_Vtbl>() };
        // SAFETY: This wrapper owns its native allocation or retained COM reference and releases it exactly once.
        unsafe { (vtable.Release)(self.0.as_ptr()) };
    }
}

#[repr(C)]
struct Listener {
    header: Header,
    callback: Mutex<Option<CallbackReference>>,
    lifetime: std::sync::Arc<connection::Lifetime>,
    service_lifetime: std::sync::Arc<connection::Lifetime>,
}
// SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
unsafe impl ComObject for Listener {
    const IID: GUID = IWRdsProtocolListener::IID;
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.lifetime.stop();
        // Release outside the mutex, including destruction without StopListen.
        let callback = self
            .callback
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(callback);
        log_event("Listener.Drop", self.header.id, None, None);
    }
}

static LISTENER_VTABLE: IWRdsProtocolListener_Vtbl = IWRdsProtocolListener_Vtbl {
    base__: unknown_vtable::<Listener>(),
    GetSettings: get_settings,
    StartListen: start_listen,
    StopListen: stop_listen,
};

struct LocalDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: This wrapper owns its native allocation or retained COM reference and releases it exactly once.
            unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }
}

struct TaskAllocation(NonNull<c_void>);

impl TaskAllocation {
    fn into_raw(self) -> *mut u8 {
        let pointer = self.0.as_ptr().cast();
        std::mem::forget(self);
        pointer
    }
}

impl Drop for TaskAllocation {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns its native allocation or retained COM reference and releases it exactly once.
        unsafe { CoTaskMemFree(Some(self.0.as_ptr())) };
    }
}

fn listener_security_descriptor() -> Result<(TaskAllocation, u32), HRESULT> {
    let mut source = LocalDescriptor(PSECURITY_DESCRIPTOR::default());
    let mut bytes = 0;
    // The conversion API returns a self-relative descriptor owned by LocalFree.
    // Explicit SY/BA access avoids assuming that a null descriptor means default.
    // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            windows::core::w!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)"),
            SDDL_REVISION_1,
            &mut source.0,
            Some(&mut bytes),
        )
    }
    .map_err(|error| error.code())?;
    // wtsdefs.idl constrains SecurityDescriptorSize to 0..=16384 bytes.
    if source.0.0.is_null() || bytes == 0 || bytes > 16_384 {
        return Err(E_UNEXPECTED);
    }
    let allocation = TaskAllocation(
        // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
        NonNull::new(unsafe { CoTaskMemAlloc(bytes as usize) }).ok_or(E_OUTOFMEMORY)?,
    );
    // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
    unsafe {
        ptr::copy_nonoverlapping(
            source.0.0.cast::<u8>(),
            allocation.0.as_ptr().cast::<u8>(),
            bytes as usize,
        );
    }
    // COM out-pointer members use the task allocator even when the caller owns
    // the outer struct. The caller frees this copy with CoTaskMemFree; Listener
    // Drop must not free it. See /windows/win32/com/memory-management-rules.
    Ok((allocation, bytes))
}

unsafe extern "system" fn get_settings(
    this: *mut c_void,
    level: WRDS_LISTENER_SETTING_LEVEL,
    out: *mut WRDS_LISTENER_SETTINGS,
) -> HRESULT {
    boundary(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // Clear the whole ABI structure, including padding, on every failure.
        // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
        unsafe { ptr::write_bytes(out, 0, 1) };
        if this.is_null() {
            return E_POINTER;
        }
        log_event(
            "Listener.GetSettings",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(level.0 as i64),
        );
        let result = if level != WRDS_LISTENER_SETTING_LEVEL_1 {
            Err(E_INVALIDARG)
        } else {
            listener_security_descriptor()
        };
        let status = match result {
            Ok((descriptor, bytes)) => {
                // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
                unsafe {
                    (*out).WRdsListenerSettingLevel = WRDS_LISTENER_SETTING_LEVEL_1;
                    let settings = &mut (*out).WRdsListenerSetting.WRdsListenerSettings1;
                    settings.MaxProtocolListenerConnectionCount = 1;
                    settings.SecurityDescriptorSize = bytes;
                    settings.pSecurityDescriptor = descriptor.into_raw();
                }
                S_OK
            }
            Err(error) => error,
        };
        log_event(
            "Listener.GetSettings.Result",
            // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(i64::from(status.0)),
        );
        status
    })
}

unsafe extern "system" fn start_listen(this: *mut c_void, callback: *mut c_void) -> HRESULT {
    boundary(|| {
        if this.is_null() || callback.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies a valid Listener and callback; the retained callback stays live during the listener operation.
        let listener = unsafe { &*this.cast::<Listener>() };
        // SAFETY: COM supplies a valid Listener and callback; the retained callback stays live during the listener operation.
        let Some(callback) = (unsafe { CallbackReference::retain(callback) }) else {
            return E_POINTER;
        };
        let previous = listener
            .callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(callback);
        // Repeated StartListen replaces the retained reference without leaking.
        drop(previous);
        log_event("Listener.StartListen", listener.header.id, None, None);
        // SAFETY: COM supplies a valid Listener and callback; the retained callback stays live during the listener operation.
        unsafe {
            connection::start(this, listener.header.id);
        }
        // A valid protected configuration and explicit controller trigger are required.
        S_OK
    })
}

unsafe extern "system" fn stop_listen(this: *mut c_void) -> HRESULT {
    boundary(|| {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid pointers for this callback; checked outputs and retained repr(C) objects remain live for the call.
        let listener = unsafe { &*this.cast::<Listener>() };
        if let Err(error) = listener.lifetime.stop() {
            return error.code();
        }
        let previous = listener
            .callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(previous);
        log_event("Listener.StopListen", listener.header.id, None, None);
        S_OK
    })
}

/// Stores the module identity only. Logging and allocation happen after loading.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == 1 {
        MODULE.store(module.0 as usize, Ordering::Relaxed);
    }
    BOOL(1)
}

/// # Safety
/// Non-null COM input/output pointers must point to valid caller-owned storage.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    boundary(|| {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe { out.write(ptr::null_mut()) };
        if clsid.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        if unsafe { *clsid } != CLSID_ANYREMOTE_PROVIDER {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory = Box::new(Factory {
            header: Header::new((&FACTORY_VTABLE as *const IClassFactory_Vtbl).cast()),
        });
        log_event("DllGetClassObject", factory.header.id, None, None);
        let raw = Box::into_raw(factory).cast();
        // SAFETY: COM supplies valid non-null ABI pointers; outputs are checked before writing and references are retained.
        unsafe {
            let result = query_interface::<Factory>(raw, iid, out);
            release::<Factory>(raw);
            result
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 && SERVER_LOCKS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::GENERIC_ALL;
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetSecurityDescriptorLength, GetSecurityDescriptorOwner, IsValidSecurityDescriptor,
        IsWellKnownSid, PSID, SE_DACL_PROTECTED, SE_SELF_RELATIVE, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };

    #[test]
    fn descriptor_is_self_relative_with_only_system_and_admin_access() {
        let (allocation, bytes) = listener_security_descriptor().unwrap();
        let descriptor = PSECURITY_DESCRIPTOR(allocation.0.as_ptr());
        // SAFETY: The test uses its own allocated ABI objects and validates pointers before inspecting their native layout.
        unsafe {
            assert!(IsValidSecurityDescriptor(descriptor).as_bool());
            assert_eq!(GetSecurityDescriptorLength(descriptor), bytes);
            assert!((1..=16_384).contains(&bytes));
            let (mut control, mut revision) = (0, 0);
            GetSecurityDescriptorControl(descriptor, &mut control, &mut revision).unwrap();
            assert_ne!(control & SE_SELF_RELATIVE.0, 0);
            assert_ne!(control & SE_DACL_PROTECTED.0, 0);
            let mut owner = PSID::default();
            let mut defaulted = BOOL(0);
            GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted).unwrap();
            assert!(IsWellKnownSid(owner, WinLocalSystemSid).as_bool());
            let mut present = BOOL(0);
            let mut dacl = ptr::null_mut();
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted).unwrap();
            assert!(present.as_bool() && !dacl.is_null());
            assert_eq!((*dacl).AceCount, 2);
            for (index, sid_type) in [WinLocalSystemSid, WinBuiltinAdministratorsSid]
                .into_iter()
                .enumerate()
            {
                let mut raw_ace = ptr::null_mut();
                GetAce(dacl, index as u32, &mut raw_ace).unwrap();
                let ace = &*raw_ace.cast::<ACCESS_ALLOWED_ACE>();
                assert_eq!(ace.Header.AceType, 0); // ACCESS_ALLOWED_ACE_TYPE
                assert_eq!(ace.Mask, GENERIC_ALL.0);
                let sid = PSID(ptr::from_ref(&ace.SidStart).cast_mut().cast());
                assert!(IsWellKnownSid(sid, sid_type).as_bool());
            }
        }
    }

    #[test]
    fn abi_lifetime_out_parameters_and_unconfigured_listener() {
        let _guard = TEST_OBJECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: This repr(C) object starts with Header and is allocated in a Box before publishing its COM pointer.
        unsafe {
            assert_eq!(DllCanUnloadNow(), S_OK);
            let mut raw = ptr::dangling_mut::<c_void>();
            assert_eq!(
                DllGetClassObject(ptr::null(), &IClassFactory::IID, &mut raw),
                E_POINTER
            );
            assert!(raw.is_null());
            assert_eq!(
                DllGetClassObject(&CLSID_ANYREMOTE_PROVIDER, &IClassFactory::IID, &mut raw),
                S_OK
            );
            let factory = IClassFactory::from_raw(raw);
            assert_eq!(DllCanUnloadNow(), S_FALSE);
            factory.LockServer(true).unwrap();
            let manager: IWRdsProtocolManager = factory.CreateInstance(None).unwrap();
            let listener = manager
                .CreateListener(windows::core::w!("AnyRemoteSession"))
                .unwrap();
            let manager_lifetime = (*manager.as_raw().cast::<Manager>())
                .service_lifetime
                .clone();
            let listener_lifetime = (*listener.as_raw().cast::<Listener>()).lifetime.clone();
            assert!(!manager_lifetime.is_stopped());
            assert!(!listener_lifetime.is_stopped());
            let mut settings = std::mem::MaybeUninit::<WRDS_LISTENER_SETTINGS>::uninit();
            ptr::write_bytes(settings.as_mut_ptr(), 0xff, 1);
            assert_eq!(
                (listener.vtable().GetSettings)(
                    listener.as_raw(),
                    WRDS_LISTENER_SETTING_LEVEL_1,
                    settings.as_mut_ptr()
                ),
                S_OK
            );
            let settings = settings.assume_init();
            assert_eq!(
                settings.WRdsListenerSettingLevel,
                WRDS_LISTENER_SETTING_LEVEL_1
            );
            let settings = settings.WRdsListenerSetting.WRdsListenerSettings1;
            assert_eq!(settings.MaxProtocolListenerConnectionCount, 1);
            let returned =
                TaskAllocation(NonNull::new(settings.pSecurityDescriptor.cast()).unwrap());
            assert_eq!(
                GetSecurityDescriptorLength(PSECURITY_DESCRIPTOR(returned.0.as_ptr())),
                settings.SecurityDescriptorSize
            );
            let mut repeated = WRDS_LISTENER_SETTINGS::default();
            assert_eq!(
                (listener.vtable().GetSettings)(
                    listener.as_raw(),
                    WRDS_LISTENER_SETTING_LEVEL_1,
                    &mut repeated
                ),
                S_OK
            );
            let repeated = TaskAllocation(
                NonNull::new(
                    repeated
                        .WRdsListenerSetting
                        .WRdsListenerSettings1
                        .pSecurityDescriptor
                        .cast(),
                )
                .unwrap(),
            );
            assert_ne!(returned.0, repeated.0);

            let mut failed = std::mem::MaybeUninit::<WRDS_LISTENER_SETTINGS>::uninit();
            for invalid in [0, 2, -1] {
                ptr::write_bytes(failed.as_mut_ptr(), 0xff, 1);
                assert_eq!(
                    (listener.vtable().GetSettings)(
                        listener.as_raw(),
                        WRDS_LISTENER_SETTING_LEVEL(invalid),
                        failed.as_mut_ptr()
                    ),
                    E_INVALIDARG
                );
                let bytes = std::slice::from_raw_parts(
                    failed.as_ptr().cast::<u8>(),
                    size_of::<WRDS_LISTENER_SETTINGS>(),
                );
                assert!(bytes.iter().all(|byte| *byte == 0));
            }
            ptr::write_bytes(failed.as_mut_ptr(), 0xff, 1);
            assert_eq!(
                get_settings(
                    ptr::null_mut(),
                    WRDS_LISTENER_SETTING_LEVEL_1,
                    failed.as_mut_ptr()
                ),
                E_POINTER
            );
            let bytes = std::slice::from_raw_parts(
                failed.as_ptr().cast::<u8>(),
                size_of::<WRDS_LISTENER_SETTINGS>(),
            );
            assert!(bytes.iter().all(|byte| *byte == 0));
            assert_eq!(
                (listener.vtable().GetSettings)(
                    listener.as_raw(),
                    WRDS_LISTENER_SETTING_LEVEL_1,
                    ptr::null_mut()
                ),
                E_POINTER
            );

            // IUnknown prefix suffices: retaining the callback must only AddRef
            // and Release it. Any attempted OnConnected would be invalid here.
            let callback = Box::into_raw(Box::new(Factory {
                header: Header::new((&FACTORY_VTABLE as *const IClassFactory_Vtbl).cast()),
            }))
            .cast::<c_void>();
            assert_eq!(
                (listener.vtable().StartListen)(listener.as_raw(), callback),
                S_OK
            );
            assert_eq!(
                (*callback.cast::<Header>())
                    .references
                    .load(Ordering::SeqCst),
                2
            );
            assert_eq!(
                (listener.vtable().StartListen)(listener.as_raw(), callback),
                S_OK
            );
            assert_eq!(
                (*callback.cast::<Header>())
                    .references
                    .load(Ordering::SeqCst),
                2
            );
            listener.StopListen().unwrap();
            listener.StopListen().unwrap();
            assert!(listener_lifetime.is_stopped());
            assert!(!manager_lifetime.is_stopped());
            assert_eq!(
                (*callback.cast::<Header>())
                    .references
                    .load(Ordering::SeqCst),
                1
            );
            assert_eq!(
                (listener.vtable().StartListen)(listener.as_raw(), callback),
                S_OK
            );
            // A repeated callback cannot revive the cancelled listener, even
            // when no worker was created before StopListen arrived.
            assert!(listener_lifetime.is_stopped());
            drop(listener);
            // The caller's settings allocation outlives the listener object.
            assert!(IsValidSecurityDescriptor(PSECURITY_DESCRIPTOR(returned.0.as_ptr())).as_bool());
            assert!(IsValidSecurityDescriptor(PSECURITY_DESCRIPTOR(repeated.0.as_ptr())).as_bool());
            assert_eq!(
                (*callback.cast::<Header>())
                    .references
                    .load(Ordering::SeqCst),
                1
            );
            release::<Factory>(callback);

            // Dropping an otherwise live listener must also cancel a worker
            // retaining its event, without stopping other manager listeners.
            let dropped_listener = manager
                .CreateListener(windows::core::w!("AnyRemoteDrop"))
                .unwrap();
            let dropped_lifetime = (*dropped_listener.as_raw().cast::<Listener>())
                .lifetime
                .clone();
            assert!(!dropped_lifetime.is_stopped());
            drop(dropped_listener);
            assert!(dropped_lifetime.is_stopped());
            assert!(!manager_lifetime.is_stopped());

            manager.Uninitialize().unwrap();
            assert!(manager_lifetime.is_stopped());
            drop(manager);

            // Destruction without Uninitialize must retire a fresh manager too.
            let dropped_manager: IWRdsProtocolManager = factory.CreateInstance(None).unwrap();
            let dropped_manager_lifetime = (*dropped_manager.as_raw().cast::<Manager>())
                .service_lifetime
                .clone();
            assert!(!dropped_manager_lifetime.is_stopped());
            drop(dropped_manager);
            assert!(dropped_manager_lifetime.is_stopped());
            factory.LockServer(false).unwrap();
            assert_eq!(factory.LockServer(false).unwrap_err().code(), E_UNEXPECTED);
            drop(factory);
            assert_eq!(DllCanUnloadNow(), S_OK);
        }
    }

    #[test]
    fn log_limits_are_checked_without_overflow() {
        assert!(record_fits(MAX_LOG_BYTES - 200, 200, MAX_LOG_EVENTS - 1));
        assert!(!record_fits(MAX_LOG_BYTES - 199, 200, 0));
        assert!(!record_fits(0, MAX_RECORD_BYTES + 1, 0));
        assert!(!record_fits(0, 1, MAX_LOG_EVENTS));
        assert!(!record_fits(u64::MAX, 1, 0));
    }

    #[test]
    fn panic_is_converted_to_hresult() {
        assert_eq!(boundary(|| panic!("test boundary")), E_UNEXPECTED);
    }
}
