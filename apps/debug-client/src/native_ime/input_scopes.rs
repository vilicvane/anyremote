//! Native TIP hints describe the remote edit field, without switching the
//! user's language profile. SetInputScopes is exported by system msctf.dll.
use anyremote_text::Context;
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HWND},
        System::LibraryLoader::*,
    },
    core::{HRESULT, s, w},
};

pub(super) fn hints(context: Option<&Context>) -> Vec<i32> {
    let mut scopes: Vec<i32> = context
        .map(|c| c.input_scopes.iter().copied().filter(|v| *v >= 0).collect())
        .unwrap_or_default();
    if scopes.is_empty() {
        scopes.push(0);
    }
    scopes
}

pub(super) fn apply(hwnd: HWND, scopes: &[i32]) {
    type Setter = unsafe extern "system" fn(
        HWND,
        *const i32,
        u32,
        *const *const u16,
        u32,
        *const u16,
        *const u16,
    ) -> HRESULT;
    static SETTER: OnceLock<Option<Setter>> = OnceLock::new();
    let api = SETTER.get_or_init(|| {
        // SAFETY: resolve the Windows SDK's SetInputScopes ABI solely from the
        // system directory. Keep one module reference while its function is cached.
        unsafe {
            let dll = LoadLibraryExW(w!("msctf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let Some(symbol) = GetProcAddress(dll, s!("SetInputScopes")) else {
                let _ = FreeLibrary(dll);
                return None;
            };
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                Setter,
            >(symbol))
        }
    });
    if let Some(set) = api {
        // SAFETY: scopes are SDK InputScope integer values; no phrase list or
        // regular expression is supplied. This runs on the HWND owner thread.
        unsafe {
            let _ = set(
                hwnd,
                scopes.as_ptr(),
                scopes.len() as u32,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
}
