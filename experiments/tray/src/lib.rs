//! Owned-fixture-only feasibility experiment; not a production hooking library.
#![cfg(windows)]
pub mod images;
mod intercept;
pub mod model;
use std::{fs::OpenOptions, io::Write, sync::Mutex};
use windows::{Win32::Foundation::HWND, core::PCWSTR};
pub const ACTION: u32 = 0x8100;
pub const CALLBACK: u32 = 0x8101;
pub const ICON_ID: u32 = 407;
pub const ICON_GUID: windows::core::GUID =
    windows::core::GUID::from_u128(0x77a6e244_786a_477a_b4b7_a0e4254d271e);
pub fn hwnd(n: usize) -> HWND {
    HWND(n as *mut _)
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn text(s: &[u16]) -> PCWSTR {
    PCWSTR(s.as_ptr())
}
static LOCK: Mutex<()> = Mutex::new(());
pub fn log(value: serde_json::Value) {
    let _guard = LOCK.lock().unwrap();
    let path = std::path::PathBuf::from(
        std::env::var_os("ANYREMOTE_TRAY_LOG").expect("explicit lab log directory"),
    )
    .join(format!("{}.jsonl", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    serde_json::to_writer(&mut file, &value).unwrap();
    file.write_all(b"\n").unwrap();
}
