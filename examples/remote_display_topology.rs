#![windows_subsystem = "windows"]
//! Dedicated VM probe. Wait for native display messages, then read the actual
//! DPI of every monitor and optionally move existing APP windows onto them.
#[path = "../src/remote_display.rs"]
mod remote_display;
#[path = "../src/window_placement.rs"]
mod window_placement;

use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::w,
};

#[derive(Parser)]
struct Args {
    #[arg(long, value_delimiter = ',', num_args = 1)]
    dpis: Vec<u32>,
    #[arg(long, value_delimiter = ',', num_args = 1)]
    hwnds: Vec<usize>,
    #[arg(long, value_delimiter = ',', num_args = 1)]
    pids: Vec<u32>,
    #[arg(long)]
    verify_legacy_rejection: bool,
    /// Exercise independent APP requests concurrently against an existing layout.
    #[arg(long)]
    update_existing: bool,
    #[arg(long)]
    out: PathBuf,
}

struct Listener(HWND);
impl Drop for Listener {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn await_monitors(dpis: &[u32]) -> Result<Vec<window_placement::Monitor>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let mut monitors = window_placement::monitors()?;
        monitors.sort_by_key(|m| m.monitor.left);
        if monitors.len() == dpis.len() && monitors.iter().zip(dpis).all(|(m, dpi)| m.dpi == *dpi) {
            return Ok(monitors);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "display configuration did not converge: {}",
            serde_json::to_string(&monitors)?
        );
        unsafe {
            // Timeout bounds the diagnostic; messages, not a periodic timer,
            // trigger each new observation of the asynchronous configuration.
            MsgWaitForMultipleObjectsEx(
                None,
                remaining.as_millis() as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn run(args: &Args) -> Result<serde_json::Value> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(
        args.hwnds.len() == args.pids.len(),
        "each HWND needs its PID"
    );
    ensure!(
        args.hwnds.is_empty() || args.hwnds.len() == args.dpis.len(),
        "one APP per monitor"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let _listener = Listener(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("AnyRemote topology observer"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            None,
            None,
        )?
    });
    let before = window_placement::monitors()?;
    let scales = if args.update_existing {
        let workers: Vec<_> = args
            .dpis
            .iter()
            .enumerate()
            .map(|(index, dpi)| {
                let dpi = *dpi;
                std::thread::spawn(move || remote_display::request_monitor_dpi(index as u32, dpi))
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("display request panicked"))
            .collect::<Result<Vec<_>>>()?
    } else {
        remote_display::request_topology(&args.dpis)?
    };
    let monitors = await_monitors(&args.dpis)?;
    let legacy_error = if args.verify_legacy_rejection {
        ensure!(
            args.dpis.len() > 1,
            "legacy rejection requires multiple displays"
        );
        let result = remote_display::request_dpi(120);
        ensure!(
            result.is_err(),
            "single-display request changed a multi-display session"
        );
        let error = format!("{:#}", result.unwrap_err());
        await_monitors(&args.dpis)?;
        Some(error)
    } else {
        None
    };
    let mut apps = Vec::new();
    for ((handle, pid), monitor) in args.hwnds.iter().zip(&args.pids).zip(&monitors) {
        let hwnd = HWND(*handle as *mut _);
        let before = window_placement::geometry(hwnd, *pid)?;
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                monitor.work_area.left + 100,
                monitor.work_area.top + 100,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        let after = window_placement::geometry(hwnd, *pid)?;
        ensure!(
            after.dpi == monitor.dpi && after.monitor == monitor.monitor,
            "APP did not adopt target monitor DPI"
        );
        apps.push(json!({"pid":pid,"hwnd":handle,"before":before,"after":after}));
    }
    Ok(
        json!({"requested_dpis":args.dpis,"requested_scales":scales,"before":before,"monitors":monitors,"apps":apps,"legacy_request_error":legacy_error}),
    )
}

fn main() {
    let args = Args::parse();
    let result = run(&args);
    let report = match &result {
        Ok(value) => json!({"ok":true,"result":value}),
        Err(error) => json!({"ok":false,"error":format!("{error:#}")}),
    };
    if std::fs::write(&args.out, serde_json::to_vec_pretty(&report).unwrap()).is_err()
        || result.is_err()
    {
        std::process::exit(1);
    }
}
