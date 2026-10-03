#![windows_subsystem = "windows"]
//! Bounded lab transaction: real DPI cycles, then restore/remove/restore.
//! No periodic polling. Display removal is awaited through WM_DISPLAYCHANGE.
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};
use windows_core::w;
#[derive(Parser)]
struct Args {
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    scale_exe: PathBuf,
    #[arg(long)]
    device_exe: PathBuf,
    #[arg(long)]
    instance: String,
}
fn virtual_monitor() -> Result<window_placement::Monitor> {
    let monitors = window_placement::monitors()?;
    let mut matches = Vec::new();
    for i in 0..64 {
        let mut d = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(None, i, &mut d, 0) }.as_bool() {
            break;
        }
        let s = |v: &[u16]| {
            String::from_utf16_lossy(&v[..v.iter().position(|c| *c == 0).unwrap_or(v.len())])
        };
        if s(&d.DeviceString) == "Virtual Display Driver"
            && s(&d.DeviceID) == "MttVDD"
            && let Some(m) = monitors.iter().find(|m| m.name == s(&d.DeviceName))
        {
            matches.push(m.clone());
        }
    }
    ensure!(
        matches.len() == 1,
        "expected exactly one active lab display"
    );
    Ok(matches.remove(0))
}
struct Observer(HWND);
impl Drop for Observer {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
fn await_removed(name: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !window_placement::monitors()?.iter().any(|m| m.name == name) {
            return Ok(());
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("display removal deadline")?;
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                None,
                remaining.as_millis().min(u32::MAX as u128) as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        ensure!(
            wait != WAIT_TIMEOUT && wait != WAIT_FAILED,
            "display removal timed out or wait failed"
        );
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
fn same(a: &window_placement::Geometry, b: &window_placement::Geometry) -> bool {
    a.window == b.window
        && a.client == b.client
        && a.dpi == b.dpi
        && a.maximized == b.maximized
        && a.minimized == b.minimized
}
fn run(a: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(!a.out.exists(), "new output required");
    std::fs::create_dir_all(&a.out)?;
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let hwnd = HWND(a.hwnd as *mut _);
    let before = window_placement::geometry(hwnd, a.pid)?;
    let before_displays = window_placement::monitors()?;
    let target_name = virtual_monitor()?.name;
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe {
        GetWindowPlacement(hwnd, &mut placement)?;
    }
    std::fs::write(
        a.out.join("before.json"),
        serde_json::to_vec_pretty(
            &json!({"pid":a.pid,"hwnd":a.hwnd,"geometry":before,"show_command":placement.showCmd,"normal_rect":[placement.rcNormalPosition.left,placement.rcNormalPosition.top,placement.rcNormalPosition.right,placement.rcNormalPosition.bottom]}),
        )?,
    )?;
    let mut stages = Vec::new();
    for (i, percent) in [100u32, 150, 200, 150, 200].into_iter().enumerate() {
        let status = Command::new(&a.scale_exe)
            .args([
                "--allow-undocumented-lab-api",
                "--percent",
                &percent.to_string(),
                "--out",
            ])
            .arg(a.out.join(format!("scale-{i}-{percent}.json")))
            .status()?;
        ensure!(status.success(), "scale helper failed at {percent}%");
        let mut lease = window_placement::PlacementLease::new(hwnd, a.pid);
        let result = (|| -> Result<_> {
            let target = virtual_monitor()?;
            ensure!(
                target.dpi == percent * 96 / 100,
                "actual display DPI mismatch"
            );
            lease.move_to_monitor(&target)?;
            let applied = lease.apply_viewport(&window_placement::ViewportSpec {
                window_mode: anyremote_probe::window_model::WindowMode::Normal,
                physical_width: 800 * percent / 100,
                physical_height: 500 * percent / 100,
                client_dpi: target.dpi,
                request_generation: i as u64 + 1,
            })?;
            ensure!(
                !applied.dpi_mismatch && !applied.constrained,
                "native viewport mismatch"
            );
            let during = window_placement::geometry(hwnd, a.pid)?;
            ensure!(during.monitor == target.monitor, "APP left virtual display");
            Ok(json!({"percent":percent,"during":during,"applied":applied}))
        })();
        let restored = lease.restore();
        let mut stage = result?;
        ensure!(restored?, "lease did not restore APP");
        let lease_restored = window_placement::geometry(hwnd, a.pid)?;
        // Windows can reposition a partly off-screen APP when the display's
        // scale changes, before the placement lease starts. The enclosing lab
        // transaction owns the fixture, so restore its earlier snapshot too.
        ensure!(
            lease_restored.dpi == before.dpi,
            "APP did not return to original DPI"
        );
        unsafe {
            SetWindowPlacement(hwnd, &placement)?;
        }
        let after = window_placement::geometry(hwnd, a.pid)?;
        ensure!(
            same(&before, &after),
            "APP restoration differs after {percent}%"
        );
        stage["restored"] = json!(after);
        stage["lease_restored_before_outer_transaction"] = json!(lease_restored);
        stages.push(stage);
        std::fs::write(
            a.out.join("cycles.json"),
            serde_json::to_vec_pretty(&stages)?,
        )?;
    }
    // Subscribe before removing the display, to cover both synchronous and
    // asynchronous PnP removal without a sleep or a periodic retry.
    let _observer = Observer(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("AnyRemote display removal observer"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            None,
            None,
        )
    }?);
    let status = Command::new(&a.device_exe)
        .args(["--stop", "--instance", &a.instance, "--out"])
        .arg(a.out.join("remove-request"))
        .status()?;
    ensure!(status.success(), "display removal request failed");
    await_removed(&target_name)?;
    let after_removal = window_placement::geometry(hwnd, a.pid)?;
    // This experiment exclusively owns the fixture for its bounded duration.
    // A product broker must additionally arbitrate local user takeover here.
    unsafe {
        SetWindowPlacement(hwnd, &placement)?;
    }
    let final_geometry = window_placement::geometry(hwnd, a.pid)?;
    ensure!(
        same(&before, &final_geometry),
        "post-removal restoration differs"
    );
    let final_displays = window_placement::monitors()?;
    for old in before_displays.iter().filter(|m| m.name != target_name) {
        let new = final_displays
            .iter()
            .find(|m| m.name == old.name)
            .context("original display disappeared")?;
        ensure!(
            old.monitor == new.monitor && old.dpi == new.dpi,
            "original display resolution/DPI changed"
        );
    }
    std::fs::write(
        a.out.join("result.json"),
        serde_json::to_vec_pretty(
            &json!({"success":true,"pid":a.pid,"hwnd":a.hwnd,"before":before,"after_removal_before_repair":after_removal,"final":final_geometry,"final_displays":final_displays,"cycles":stages,"removal_wait":"display_messages_with_failure_deadline","scope":"exclusive_lab_fixture_normal_disconnect"}),
        )?,
    )?;
    Ok(())
}
fn main() {
    let a = Args::parse();
    if let Err(e) = run(&a) {
        let _ = std::fs::create_dir_all(&a.out);
        let _ = std::fs::write(
            a.out.join("error.json"),
            serde_json::to_vec_pretty(&json!({"error":format!("{e:#}")})).unwrap_or_default(),
        );
        std::process::exit(1);
    }
}
