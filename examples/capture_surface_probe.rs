//! VM-only comparison of WGC surfaces with visible APP content.
#[path = "../src/capture.rs"]
#[allow(dead_code)]
mod capture;
#[path = "../src/host_events.rs"]
mod host_events;
use anyhow::{Result, ensure};
use clap::Parser;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HWND, UI::HiDpi::*};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    secondary: bool,
    /// Save the first available frame without asserting the fixture's colors.
    #[arg(long)]
    snapshot: bool,
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    ensure!(!args.out.exists(), "output already exists");
    fs::create_dir_all(&args.out)?;
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
    }
    let wake = host_events::MessageWake::new()?;
    let signal = wake.clone();
    let mut cap = capture::WindowCapture::new_event_driven_with_secondary(
        HWND(args.hwnd as *mut _),
        args.secondary,
        false,
        move || signal.notify(),
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut observations = vec![];
    let mut latest = None;
    let mut passed = false;
    loop {
        if let Some(frame) = cap.try_latest_frame()? {
            let mut white = 0;
            let mut total = 0;
            for y in frame.height / 5..frame.height / 3 {
                for x in frame.width / 10..frame.width * 9 / 10 {
                    let at = ((y * frame.width + x) * 4) as usize;
                    white += usize::from(frame.bgra[at..at + 3].iter().all(|v| *v >= 250));
                    total += 1;
                }
            }
            passed = white as f64 / (total as f64) > 0.85;
            observations.push(json!({"width":frame.width,"height":frame.height,"white":white,"total":total,"timestamp":frame.timestamp_100ns}));
            latest = Some(frame);
            if passed || args.snapshot {
                break;
            }
        }
        if Instant::now() >= deadline || wake.wait_until(Some(deadline)).is_err() {
            break;
        }
    }
    if let Some(frame) = latest {
        let mut rgba = frame.bgra;
        for p in rgba.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255;
        }
        let mut encoder = png::Encoder::new(
            fs::File::create(args.out.join("surface.png"))?,
            frame.width,
            frame.height,
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&rgba)?;
    }
    fs::write(
        args.out.join("report.json"),
        serde_json::to_vec_pretty(&json!({"passed":passed,"observations":observations}))?,
    )?;
    ensure!(args.out.join("surface.png").exists(), "no captured frame");
    ensure!(passed || args.snapshot, "expected page pixels absent");
    Ok(())
}
