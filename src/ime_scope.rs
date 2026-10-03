//! Native input hints for the client window; no text or language settings change.
use anyremote_ime_bridge::model::Context;
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, FreeLibrary, HWND},
        System::{LibraryLoader::*, Threading::GetCurrentThreadId},
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    },
    core::{HRESULT, s, w},
};
type SetScopes = unsafe extern "system" fn(
    hwnd: HWND,
    scopes: *const i32,
    count: u32,
    phrases: *const *mut u16,
    phrase_count: u32,
    regex: *const u16,
    srgs: *const u16,
) -> HRESULT;
fn setter() -> windows::core::Result<SetScopes> {
    static API: OnceLock<Option<SetScopes>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let module = LoadLibraryExW(w!("msctf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let Some(export) = GetProcAddress(module, s!("SetInputScopes")) else {
            let _ = FreeLibrary(module);
            return None;
        };
        // Keep this single module reference for the lifetime of the cached API.
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            SetScopes,
        >(export))
    })
    .ok_or_else(|| E_NOTIMPL.into())
}
pub fn hints(context: Option<&Context>) -> Vec<i32> {
    if context.is_some_and(|c| c.sensitive) {
        return vec![31];
    }
    let mut scopes = context
        .map(|c| {
            c.input_scopes
                .iter()
                .copied()
                .filter(|v| *v >= 0)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    scopes.sort_unstable();
    scopes.dedup();
    if scopes.is_empty() {
        scopes.push(0);
    }
    scopes
}
pub fn apply(hwnd: HWND, scopes: &[i32]) -> windows::core::Result<()> {
    unsafe {
        if scopes.is_empty()
            || scopes.len() > 128
            || GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId()
        {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        setter()?(
            hwnd,
            scopes.as_ptr(),
            scopes.len() as u32,
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
        .ok()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sensitive_and_custom_hints_do_not_reuse_the_previous_field() {
        let mut c = Context {
            input_scopes: vec![5, 5, -1],
            ..Default::default()
        };
        assert_eq!(hints(Some(&c)), vec![5]);
        c.sensitive = true;
        assert_eq!(hints(Some(&c)), vec![31]);
        assert_eq!(hints(None), vec![0]);
    }
}
