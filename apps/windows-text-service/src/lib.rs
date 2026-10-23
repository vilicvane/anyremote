//! DLL exports for the matching AnyRemote remote text implementation.

#[cfg(windows)]
use anyremote_windows_text::service_support;

/// Version of the package-private hook/mapping implementation ABI.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn AnyRemoteTextAbiVersion() -> u32 {
    service_support::ABI_VERSION
}
#[cfg(windows)]
use windows::{
    Win32::Foundation::{LPARAM, LRESULT, WPARAM},
    core::{GUID, HRESULT},
};

/// Windows hook export, installed only on an explicitly authorized target thread.
/// # Safety
/// Arguments must be supplied by Windows as a WH_CALLWNDPROC callback.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AnyRemoteTextHook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the caller contract is the implementation's Windows hook contract.
    unsafe { service_support::hook(code, wp, lp) }
}

/// COM class factory export.
/// # Safety
/// GUIDs and output pointer must satisfy the COM DllGetClassObject ABI.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    output: *mut *mut core::ffi::c_void,
) -> HRESULT {
    // SAFETY: pointers follow the documented COM export contract.
    unsafe { service_support::class_object(clsid, iid, output) }
}

/// COM unload query.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    service_support::can_unload()
}
