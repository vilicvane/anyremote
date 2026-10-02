#![windows_subsystem = "windows"]
//! Dedicated lab query. Creates only hidden PMv2 probes; changes no display mode,
//! scaling, APP placement, focus, or DPI-awareness setting of another process.
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Result, ensure};
use clap::Parser;
use std::path::PathBuf;
use windows::Win32::{
    Foundation::HWND,
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, requires = "pid")]
    hwnd: Option<usize>,
    #[arg(long, requires = "hwnd")]
    pid: Option<u32>,
}
fn run(args: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    ensure!(!args.out.exists(), "choose a new report path");
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let monitors = window_placement::monitors()?;
    let source = match (args.hwnd, args.pid) {
        (Some(hwnd), Some(pid)) => Some(window_placement::geometry(HWND(hwnd as *mut _), pid)?),
        _ => None,
    };
    std::fs::write(
        &args.out,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version":1,"display_settings_changed":false,
            "dpi_query_method":"GetDpiForWindow on hidden PMv2 probe in each active monitor",
            "monitors":monitors,"source_hwnd":args.hwnd,"source_pid":args.pid,"source":source,
        }))?,
    )?;
    Ok(())
}
fn main() {
    let args = Args::parse();
    if let Err(error) = run(&args) {
        let mut path = args.out.as_os_str().to_os_string();
        path.push(".error.json");
        let _ = std::fs::write(
            PathBuf::from(path),
            serde_json::to_vec_pretty(&serde_json::json!({"error":format!("{error:#}")}))
                .unwrap_or_default(),
        );
        std::process::exit(1);
    }
}
