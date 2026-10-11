//! Bounded, Windows-only feasibility probe, not a production injection library.
#![cfg(windows)]

pub mod images;
mod intercept;
pub mod model;
pub mod progress;

use std::{fs::OpenOptions, io::Write, sync::Mutex};
use windows::{Win32::Foundation::HWND, core::PCWSTR};

pub const PUBLISH: u32 = 0x8001;
pub const UPDATE: u32 = 0x8002;
pub const REPLACE_LIST: u32 = 0x8003;
pub const REPLAY: u32 = 0x8004;
pub const READY: u32 = 0x8005;
pub const PROGRESS_STATE: u32 = 0x8006;
pub const PROGRESS_VALUE: u32 = 0x8007;
pub const EXTRA_WINDOW: u32 = 0x8008;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn hwnd(n: usize) -> HWND {
    HWND(n as *mut _)
}

pub fn text(s: &[u16]) -> PCWSTR {
    PCWSTR(s.as_ptr())
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log(value: serde_json::Value) {
    let _guard = LOG_LOCK.lock().unwrap();
    let directory = std::env::var_os("ANYREMOTE_THUMBBAR_LOG").expect("explicit lab log directory");
    let path = std::path::PathBuf::from(directory).join(format!("{}.jsonl", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    serde_json::to_writer(&mut file, &value).unwrap();
    file.write_all(b"\n").unwrap();
}
