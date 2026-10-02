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
        WindowsAndMessaging::{
            GetWindowPlacement, SW_MAXIMIZE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT,
        },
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
    #[arg(long, conflicts_with_all = ["x", "y", "width", "height", "maximize", "restore_window"])]
    fit: bool,
    #[arg(long, requires = "fit")]
    restore_after_fit: bool,
    #[arg(long, allow_hyphen_values = true)]
    x: Option<i32>,
    #[arg(long, allow_hyphen_values = true)]
    y: Option<i32>,
    /// Native outer-window width in physical pixels, independent of viewport adaptation.
    #[arg(long, value_parser = clap::value_parser!(i32).range(1..=16384))]
    width: Option<i32>,
    /// Native outer-window height in physical pixels, independent of viewport adaptation.
    #[arg(long, value_parser = clap::value_parser!(i32).range(1..=16384))]
    height: Option<i32>,
    #[arg(long, conflicts_with_all = ["restore_window", "x", "y", "width", "height"])]
    maximize: bool,
    #[arg(long, conflicts_with_all = ["x", "y", "width", "height"])]
    restore_window: bool,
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
    let mut lease = window_placement::PlacementLease::new(hwnd, a.pid);
    if a.fit {
        lease.fit()?;
    }
    if a.maximize || a.restore_window {
        // Simulate the APP's local native placement change. Do not use the
        // remote host's lease, whose conditional restoration is under test.
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        window_placement::geometry(hwnd, a.pid)?;
        unsafe {
            GetWindowPlacement(hwnd, &mut placement)?;
            placement.showCmd = if a.maximize {
                SW_MAXIMIZE.0 as u32
            } else {
                SW_SHOWNOACTIVATE.0 as u32
            };
            SetWindowPlacement(hwnd, &placement)?;
        }
    }
    if a.x.is_some() || a.y.is_some() || a.width.is_some() || a.height.is_some() {
        let current = window_placement::geometry(hwnd, a.pid)?;
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
        if a.x.is_none() && a.y.is_none() {
            flags |= SWP_NOMOVE;
        }
        if a.width.is_none() && a.height.is_none() {
            flags |= SWP_NOSIZE;
        }
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                a.x.unwrap_or(current.window.left),
                a.y.unwrap_or(current.window.top),
                a.width
                    .unwrap_or(current.window.right - current.window.left),
                a.height
                    .unwrap_or(current.window.bottom - current.window.top),
                flags,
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
