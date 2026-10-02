#![windows_subsystem = "windows"]
//! Enumerate modes, or change only the dedicated VM's third-party virtual adapter.
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::path::PathBuf;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_core::PCWSTR;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, requires = "height")]
    width: Option<u32>,
    #[arg(long, requires = "width")]
    height: Option<u32>,
}
fn string(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|v| *v == 0).unwrap_or(s.len())])
}
fn mode() -> DEVMODEW {
    DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    }
}
fn run(a: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    ensure!(!a.out.exists(), "use a new result path");
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let before = window_placement::monitors()?;
        let mut adapters = vec![];
        let mut virtual_devices = vec![];
        for i in 0..64 {
            let mut d = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(None, i, &mut d, 0).as_bool() {
                break;
            }
            adapters.push(json!({"name":string(&d.DeviceName),"description":string(&d.DeviceString),"id":string(&d.DeviceID),"flags":d.StateFlags.0}));
            if string(&d.DeviceString) == "Virtual Display Driver"
                && d.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
            {
                virtual_devices.push(d);
            }
        }
        ensure!(
            virtual_devices.len() == 1,
            "expected exactly one active Virtual Display Driver adapter: {adapters:?}"
        );
        let device = &virtual_devices[0];
        let name = PCWSTR(device.DeviceName.as_ptr());
        let mut current = mode();
        ensure!(
            EnumDisplaySettingsExW(
                name,
                ENUM_CURRENT_SETTINGS,
                &mut current,
                ENUM_DISPLAY_SETTINGS_FLAGS(0)
            )
            .as_bool(),
            "read current virtual mode"
        );
        let old = [
            current.dmPelsWidth,
            current.dmPelsHeight,
            current.dmDisplayFrequency,
        ];
        let mut available = vec![];
        let mut selected = None;
        for i in 0..4096 {
            let mut m = mode();
            if !EnumDisplaySettingsExW(
                name,
                ENUM_DISPLAY_SETTINGS_MODE(i),
                &mut m,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
            {
                break;
            }
            available.push([m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency]);
            if Some(m.dmPelsWidth) == a.width
                && Some(m.dmPelsHeight) == a.height
                && m.dmDisplayFrequency == 60
            {
                selected = Some(m);
            }
        }
        available.sort();
        available.dedup();
        let mut changed = false;
        if a.width.is_some() {
            let selected = selected.ok_or_else(|| {
                anyhow::anyhow!("requested 60 Hz mode unavailable: {available:?}")
            })?;
            current.dmPelsWidth = selected.dmPelsWidth;
            current.dmPelsHeight = selected.dmPelsHeight;
            current.dmDisplayFrequency = selected.dmDisplayFrequency;
            current.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
            ensure!(
                ChangeDisplaySettingsExW(name, Some(&current), None, CDS_TEST, None)
                    == DISP_CHANGE_SUCCESSFUL,
                "virtual mode test failed"
            );
            ensure!(
                ChangeDisplaySettingsExW(name, Some(&current), None, CDS_TYPE(0), None)
                    == DISP_CHANGE_SUCCESSFUL,
                "virtual mode apply failed"
            );
            changed = true;
        }
        let after = window_placement::monitors()?;
        for old in &before {
            if old.name != string(&device.DeviceName) {
                let new = after
                    .iter()
                    .find(|m| m.name == old.name)
                    .ok_or_else(|| anyhow::anyhow!("existing monitor disappeared"))?;
                ensure!(
                    new.monitor == old.monitor
                        && new.work_area == old.work_area
                        && new.dpi == old.dpi,
                    "existing monitor changed"
                );
            }
        }
        std::fs::write(
            &a.out,
            serde_json::to_vec_pretty(
                &json!({"virtual_device":string(&device.DeviceName),"adapters":adapters,"original_mode":old,"available_modes":available,"changed":changed,"before":before,"after":after}),
            )?,
        )?;
    }
    Ok(())
}
fn main() {
    let a = Args::parse();
    if let Err(e) = run(&a) {
        let _ = std::fs::write(
            a.out.with_extension("error.json"),
            serde_json::to_vec_pretty(&json!({"error":format!("{e:#}")})).unwrap_or_default(),
        );
        std::process::exit(1);
    }
}
