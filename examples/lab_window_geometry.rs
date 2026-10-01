#![windows_subsystem = "windows"]
//! Dedicated lab control, never part of the remote input protocol.
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Result, ensure};
use clap::Parser;
use std::path::PathBuf;
use windows::Win32::{
    Foundation::HWND,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
        WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos},
    },
};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    fit: bool,
    #[arg(long)]
    restore_after_fit: bool,
    #[arg(long, allow_hyphen_values = true)]
    x: Option<i32>,
    #[arg(long, allow_hyphen_values = true)]
    y: Option<i32>,
}
fn run(a: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let hwnd = HWND(a.hwnd as *mut _);
    let before = window_placement::geometry(hwnd, a.pid)?;
    ensure!(
        !(a.fit && (a.x.is_some() || a.y.is_some())),
        "choose fit or move"
    );
    let mut lease = window_placement::PlacementLease::new(hwnd, a.pid);
    if a.fit {
        lease.fit()?;
    }
    if let (Some(x), Some(y)) = (a.x, a.y) {
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            )?;
        }
    }
    let after = window_placement::geometry(hwnd, a.pid)?;
    let restored = if a.restore_after_fit {
        Some(lease.restore()?)
    } else {
        None
    };
    let final_geometry = window_placement::geometry(hwnd, a.pid)?;
    std::fs::write(
        &a.out,
        serde_json::to_vec_pretty(
            &serde_json::json!({"pid":a.pid,"hwnd":a.hwnd,"before":before,"after":after,"restored":restored,"final":final_geometry}),
        )?,
    )?;
    Ok(())
}
fn main() {
    let a = Args::parse();
    if let Err(e) = run(&a) {
        let _ = std::fs::write(
            &a.out,
            format!(
                "{{\"error\":{}}}",
                serde_json::to_string(&format!("{e:#}")).unwrap()
            ),
        );
        std::process::exit(1);
    }
}
