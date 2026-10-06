#![windows_subsystem = "windows"]
#[path = "../host_events.rs"]
mod host_events;
#[path = "../privileged_input.rs"]
#[allow(dead_code)]
mod privileged_input;
#[path = "../session.rs"]
#[allow(dead_code)]
mod session;
use anyhow::Result;
use clap::Parser;
use windows::Win32::{Foundation::HWND, UI::HiDpi::*};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    pipe: String,
    #[arg(long)]
    client_pid: u32,
    #[arg(long)]
    root_pid: u32,
    #[arg(long)]
    root_hwnd: usize,
    #[arg(long)]
    out: std::path::PathBuf,
}
fn run(a: &Args) -> Result<serde_json::Value> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    privileged_input::serve(
        &a.pipe,
        a.client_pid,
        HWND(a.root_hwnd as *mut _),
        a.root_pid,
    )
}
fn main() {
    let a = Args::parse();
    let report = match run(&a) {
        Ok(r) => r,
        Err(e) => serde_json::json!({"error":format!("{e:#}")}),
    };
    let failed = !report["error"].is_null() || report["pending_releases"].as_u64().unwrap_or(0) > 0;
    let _ = std::fs::write(&a.out, serde_json::to_vec_pretty(&report).unwrap());
    if failed {
        std::process::exit(1)
    }
}
