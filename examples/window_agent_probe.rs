#[path = "../src/window_agent.rs"]
mod window_agent;
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Result, ensure};
use clap::Parser;
use windows::Win32::{
    Foundation::HWND,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    dll: std::path::PathBuf,
    #[arg(long)]
    out: std::path::PathBuf,
}
fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME")?.eq_ignore_ascii_case("ANYREMOTE-LAB"),
        "VM only"
    );
    let a = Args::parse();
    let h = HWND(a.hwnd as *mut _);
    let phase = |name: &str| {
        let _ = std::fs::write(a.out.with_extension("phase"), name);
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let mut saved = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe {
        GetWindowPlacement(h, &mut saved)?;
    }
    phase("attaching");
    let agent = window_agent::Agent::attach(h, a.pid, &a.dll)?;
    phase("attached");
    let result = (|| -> Result<serde_json::Value> {
        agent.update(800, 500)?;
        phase("maximizing");
        unsafe {
            let _ = ShowWindow(h, SW_MAXIMIZE);
        }
        phase("sizing");
        for _ in 0..2 {
            let g = window_placement::geometry(h, a.pid)?;
            unsafe {
                SetWindowPos(
                    h,
                    None,
                    0,
                    0,
                    800 + g.window.right - g.window.left - g.client.right + g.client.left,
                    500 + g.window.bottom - g.window.top - g.client.bottom + g.client.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
        }
        let after = window_placement::geometry(h, a.pid)?;
        ensure!(
            after.maximized
                && after.client.right - after.client.left == 800
                && after.client.bottom - after.client.top == 500,
            "bounded native max failed: {after:?}"
        );
        Ok(serde_json::json!({"success":true,"maximized":after}))
    })();
    phase("detaching");
    drop(agent);
    phase("restoring");
    unsafe {
        SetWindowPlacement(h, &saved)?;
    }
    let report = match &result {
        Ok(r) => r.clone(),
        Err(e) => serde_json::json!({"success":false,"error":format!("{e:#}")}),
    };
    std::fs::write(&a.out, serde_json::to_vec_pretty(&report)?)?;
    phase("finished");
    result.map(|_| ())
}
