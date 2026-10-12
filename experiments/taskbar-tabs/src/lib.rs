//! Bounded Windows x64 experiment; not a general injection library.
pub mod app;
pub mod bitmap;
pub mod capture;
pub mod model;

use std::{
    io::Write,
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{Foundation::HWND, System::Performance::*},
    core::PCWSTR,
};

pub const PUBLISH: u32 = 0x8101;
pub const REORDER: u32 = 0x8102;
pub const CHANGE: u32 = 0x8103;
pub const ACTIVATE: u32 = 0x8104;
pub const MINIMIZE: u32 = 0x8105;
pub const RESTORE: u32 = 0x8106;
pub const UPDATE_SNAPSHOT: u32 = 0x8107;
pub const LOCAL_ACTION: u32 = 0x8108;

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
pub fn text(value: &[u16]) -> PCWSTR {
    PCWSTR(value.as_ptr())
}
pub fn hwnd(value: u64) -> HWND {
    HWND(value as usize as *mut _)
}

pub fn log(mut value: serde_json::Value) {
    static LOCK: Mutex<u64> = Mutex::new(0);
    static FREQUENCY: OnceLock<Option<i64>> = OnceLock::new();
    let mut seq = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *seq += 1;
    value["sequence"] = (*seq).into();
    value["pid"] = std::process::id().into();
    value["timestamp_us"] = serde_json::json!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_micros())
    );
    let mut counter = 0;
    value["qpc"] = serde_json::json!(
        unsafe { QueryPerformanceCounter(&mut counter) }
            .ok()
            .map(|()| counter)
    );
    value["qpc_frequency"] = serde_json::json!(*FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency) }
            .ok()
            .map(|()| frequency)
    }));
    if let Ok(directory) = std::env::var("ANYREMOTE_TABS_LOG") {
        let path = std::path::Path::new(&directory).join(format!("{}.jsonl", std::process::id()));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{value}");
        }
    }
}
