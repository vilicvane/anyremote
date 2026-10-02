#![windows_subsystem = "windows"]
//! Lab-only investigation of the undocumented per-source DPI packets (-3/-4).
//! ABI/relative scale semantics cross-checked against MartinGC94/DisplayConfig,
//! commit 7de36ba395a393c497be64581cc54bd320c9c2f0. Not a supported product API.
#[path = "../src/window_placement.rs"]
mod window_placement;
use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::path::PathBuf;
use windows::Win32::{
    Devices::Display::*, Foundation::ERROR_INSUFFICIENT_BUFFER, Graphics::Gdi::*, UI::HiDpi::*,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    percent: Option<u32>,
    #[arg(long)]
    allow_undocumented_lab_api: bool,
}
#[repr(C)]
#[derive(Default)]
struct GetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    minimum: i32,
    current: i32,
    maximum: i32,
}
#[repr(C)]
struct SetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    relative: i32,
}
const SCALES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];
fn string(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}
fn paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>> {
    for _ in 0..4 {
        let (mut np, mut nm) = (0, 0);
        unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).ok()?;
        }
        ensure!(np <= 64 && nm <= 512, "display topology exceeds lab limits");
        let mut p = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut m = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut np,
                p.as_mut_ptr(),
                &mut nm,
                m.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        status.ok()?;
        p.truncate(np as usize);
        return Ok(p);
    }
    anyhow::bail!("display topology kept changing");
}
fn requested_offset(percent: u32, minimum: i32, maximum: i32) -> Result<i32> {
    ensure!(
        minimum <= 0
            && maximum >= 0
            && i64::from(maximum) - i64::from(minimum) < SCALES.len() as i64,
        "unexpected DPI range"
    );
    let index = SCALES
        .iter()
        .position(|p| *p == percent)
        .ok_or_else(|| anyhow::anyhow!("unsupported scale"))? as i32;
    let relative = index
        .checked_add(minimum)
        .ok_or_else(|| anyhow::anyhow!("scale overflow"))?;
    ensure!(
        (minimum..=maximum).contains(&relative),
        "requested scale exceeds display capabilities"
    );
    Ok(relative)
}
fn run(a: &Args) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated lab VM only"
    );
    ensure!(
        a.allow_undocumented_lab_api,
        "explicit lab-only ABI opt-in required"
    );
    ensure!(!a.out.exists(), "use a new result path");
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let before = window_placement::monitors()?;
    let mut candidates = Vec::new();
    for p in paths()? {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of_val(&source) as u32,
            adapterId: p.sourceInfo.adapterId,
            id: p.sourceInfo.id,
        };
        ensure!(
            unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == 0,
            "read display source identity"
        );
        let mut d = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let name = string(&source.viewGdiDeviceName);
        // Resolve the current source from its actual adapter identity each run.
        let mut verified = false;
        for i in 0..64 {
            if !unsafe { EnumDisplayDevicesW(None, i, &mut d, 0) }.as_bool() {
                break;
            }
            if string(&d.DeviceName) == name {
                verified = string(&d.DeviceString) == "Virtual Display Driver"
                    && string(&d.DeviceID).contains("MttVDD");
                break;
            }
        }
        if !verified {
            continue;
        }
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        target.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of_val(&target) as u32,
            adapterId: p.targetInfo.adapterId,
            id: p.targetInfo.id,
        };
        ensure!(
            unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } == 0,
            "read target identity"
        );
        candidates.push((
            p,
            name,
            string(&target.monitorDevicePath),
            string(&d.DeviceID),
        ));
    }
    ensure!(
        candidates.len() == 1,
        "expected one unambiguous lab virtual display, got {}",
        candidates.len()
    );
    let (p, name, target, adapter) = &candidates[0];
    let mut get = GetScale::default();
    get.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
        size: std::mem::size_of_val(&get) as u32,
        adapterId: p.sourceInfo.adapterId,
        id: p.sourceInfo.id,
    };
    ensure!(
        unsafe { DisplayConfigGetDeviceInfo(&mut get.header) } == 0,
        "undocumented DPI query unsupported"
    );
    let old = [get.minimum, get.current, get.maximum];
    if let Some(percent) = a.percent {
        let set = SetScale {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                size: std::mem::size_of::<SetScale>() as u32,
                ..get.header
            },
            relative: requested_offset(percent, get.minimum, get.maximum)?,
        };
        ensure!(
            unsafe { DisplayConfigSetDeviceInfo(&set.header) } == 0,
            "undocumented DPI set rejected"
        );
        ensure!(
            unsafe { DisplayConfigGetDeviceInfo(&mut get.header) } == 0,
            "DPI readback failed"
        );
        ensure!(get.current == set.relative, "DPI packet readback differs");
    }
    let after = window_placement::monitors()?;
    for original in &before {
        let actual = after
            .iter()
            .find(|m| m.name == original.name)
            .ok_or_else(|| anyhow::anyhow!("monitor disappeared"))?;
        ensure!(
            actual.monitor == original.monitor,
            "monitor geometry changed"
        );
        if original.name != *name {
            ensure!(actual.dpi == original.dpi, "existing monitor DPI changed");
        }
    }
    let actual = after
        .iter()
        .find(|m| m.name == *name)
        .ok_or_else(|| anyhow::anyhow!("virtual display disappeared"))?;
    if let Some(percent) = a.percent {
        ensure!(
            actual.dpi == percent * 96 / 100,
            "actual monitor DPI not yet applied"
        );
    }
    std::fs::write(
        &a.out,
        serde_json::to_vec_pretty(
            &json!({"api":"undocumented_lab_only","gdi_name":name,"monitor_device_path":target,"adapter_device_id":adapter,"source_id":p.sourceInfo.id,"target_id":p.targetInfo.id,"relative_before":old,"relative_after":[get.minimum,get.current,get.maximum],"requested_percent":a.percent,"before":before,"after":after}),
        )?,
    )?;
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_to_recommended() {
        assert_eq!(requested_offset(150, -4, 7).unwrap(), -2);
        assert_eq!(requested_offset(200, -4, 7).unwrap(), 0);
    }
    #[test]
    fn refuses_unknown_or_out_of_range() {
        for args in [
            (110, -4, 7),
            (500, -4, 2),
            (100, 1, 2),
            (100, i32::MIN, i32::MAX),
        ] {
            assert!(requested_offset(args.0, args.1, args.2).is_err());
        }
    }
}
