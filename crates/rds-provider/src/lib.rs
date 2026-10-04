//! Default: passive RDS COM lifecycle observer. The explicit lab-connection
//! feature adds an administrator-triggered, disposable-VM connection probe.
//!
//! All interface pointers use the SDK vtable types. Raw entry points are needed
//! because the generated implementation helpers cannot clear failed out-params.
//! As with normal COM, non-null pointers supplied by the caller must be valid.

#![cfg(windows)]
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

pub const CLSID_ANYREMOTE_PROVIDER: GUID = GUID::from_u128(0x81ff33ae_3817_461e_a535_2925bf119456);
pub const RECOMMENDED_LISTENER: &str = "AnyRemoteProbe";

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

#[cfg(feature = "lab-connection")]
mod lab_connection;

#[derive(Serialize)]
struct Event {
    callback: &'static str,
    object_id: u64,
    pid: u32,
    unix_ms: u64,
    session_id: Option<u32>,
    value: Option<i64>,
}

fn module_log_path() -> Option<PathBuf> {
    let module = MODULE.load(Ordering::Relaxed);
    if module == 0 {
        return None;
    }
    let mut path = vec![0u16; 32_768];
    // DllMain stores this module's handle, never the process executable handle.
    let len = unsafe { GetModuleFileNameW(Some(HMODULE(module as *mut c_void)), &mut path) };
    if len == 0 || len as usize >= path.len() {
        return None;
    }
    let mut path = PathBuf::from(OsString::from_wide(&path[..len as usize]));
    path.pop();
    // The installer owns directory creation and grants write access only here.
    path.push("logs");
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

fn log_event(callback: &'static str, object_id: u64, session_id: Option<u32>, value: Option<i64>) {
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
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *iid };
        if iid != IUnknown::IID && iid != T::IID {
            return E_NOINTERFACE;
        }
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
    let header = unsafe { &*this.cast::<Header>() };
    // Saturating at MAX intentionally leaks instead of wrapping a live refcount.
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
        let header = unsafe { &*this.cast::<Header>() };
        let previous = header
            .references
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n != u32::MAX).then(|| n.checked_sub(1)).flatten()
            });
        match previous {
            Ok(1) => {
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
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        #[cfg(feature = "lab-connection")]
        let service_ready = match lab_connection::ServiceReady::new() {
            Ok(ready) => ready,
            Err(error) => return error.code(),
        };
        let manager = Box::new(Manager {
            header: Header::new((&MANAGER_VTABLE as *const IWRdsProtocolManager_Vtbl).cast()),
            #[cfg(feature = "lab-connection")]
            service_ready,
        });
        log_event("Manager.Created", manager.header.id, None, None);
        let raw = Box::into_raw(manager).cast();
        unsafe {
            let result = query_interface::<Manager>(raw, iid, out);
            release::<Manager>(raw);
            result
        }
    })
}

fn update_server_locks(lock: bool) -> HRESULT {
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
    #[cfg(feature = "lab-connection")]
    service_ready: std::sync::Arc<lab_connection::ServiceReady>,
}
unsafe impl ComObject for Manager {
    const IID: GUID = IWRdsProtocolManager::IID;
}

impl Drop for Manager {
    fn drop(&mut self) {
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
        unsafe { out.write(ptr::null_mut()) };
        if this.is_null() || name.is_null() {
            return E_POINTER;
        }
        // No caller string is read or logged; even an unterminated name is safe.
        let listener = Box::new(Listener {
            header: Header::new((&LISTENER_VTABLE as *const IWRdsProtocolListener_Vtbl).cast()),
            callback: Mutex::new(None),
            #[cfg(feature = "lab-connection")]
            service_ready: unsafe { &*this.cast::<Manager>() }.service_ready.clone(),
        });
        log_event(
            "Manager.CreateListener",
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(listener.header.id as i64),
        );
        log_event("Listener.Created", listener.header.id, None, None);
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
            unsafe { (*this.cast::<Header>()).id },
            None,
            Some(unsafe { (*state).RcmServiceState.0 } as i64),
        );
        #[cfg(feature = "lab-connection")]
        if let Err(error) = unsafe { &*this.cast::<Manager>() }
            .service_ready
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
            unsafe { (*this.cast::<Header>()).id },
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
        log_event(
            "Manager.Uninitialize",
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
        let vtable = unsafe { &**raw.as_ptr().cast::<*const IUnknown_Vtbl>() };
        unsafe { (vtable.AddRef)(raw.as_ptr()) };
        Some(Self(raw))
    }
}

impl Drop for CallbackReference {
    fn drop(&mut self) {
        let vtable = unsafe { &**self.0.as_ptr().cast::<*const IUnknown_Vtbl>() };
        unsafe { (vtable.Release)(self.0.as_ptr()) };
    }
}

#[repr(C)]
struct Listener {
    header: Header,
    callback: Mutex<Option<CallbackReference>>,
    #[cfg(feature = "lab-connection")]
    service_ready: std::sync::Arc<lab_connection::ServiceReady>,
}
unsafe impl ComObject for Listener {
    const IID: GUID = IWRdsProtocolListener::IID;
}

impl Drop for Listener {
    fn drop(&mut self) {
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
        unsafe { CoTaskMemFree(Some(self.0.as_ptr())) };
    }
}

fn listener_security_descriptor() -> Result<(TaskAllocation, u32), HRESULT> {
    let mut source = LocalDescriptor(PSECURITY_DESCRIPTOR::default());
    let mut bytes = 0;
    // The conversion API returns a self-relative descriptor owned by LocalFree.
    // Explicit SY/BA access avoids assuming that a null descriptor means default.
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
        NonNull::new(unsafe { CoTaskMemAlloc(bytes as usize) }).ok_or(E_OUTOFMEMORY)?,
    );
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
        unsafe { ptr::write_bytes(out, 0, 1) };
        if this.is_null() {
            return E_POINTER;
        }
        log_event(
            "Listener.GetSettings",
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
        let listener = unsafe { &*this.cast::<Listener>() };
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
        #[cfg(feature = "lab-connection")]
        unsafe {
            lab_connection::start(this, listener.header.id);
        }
        // The default build remains passive. The lab feature additionally needs
        // the dedicated VM name and an administrator-created trigger event.
        S_OK
    })
}

unsafe extern "system" fn stop_listen(this: *mut c_void) -> HRESULT {
    boundary(|| {
        if this.is_null() {
            return E_POINTER;
        }
        let listener = unsafe { &*this.cast::<Listener>() };
        #[cfg(feature = "lab-connection")]
        lab_connection::stop(listener.header.id);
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
        unsafe { out.write(ptr::null_mut()) };
        if clsid.is_null() || iid.is_null() {
            return E_POINTER;
        }
        if unsafe { *clsid } != CLSID_ANYREMOTE_PROVIDER {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory = Box::new(Factory {
            header: Header::new((&FACTORY_VTABLE as *const IClassFactory_Vtbl).cast()),
        });
        log_event("DllGetClassObject", factory.header.id, None, None);
        let raw = Box::into_raw(factory).cast();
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
    fn abi_lifetime_out_parameters_and_passive_listener() {
        let _guard = TEST_OBJECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
                .CreateListener(windows::core::w!("AnyRemoteProbe"))
                .unwrap();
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
            drop(manager);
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
