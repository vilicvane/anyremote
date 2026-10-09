//! VM-only whole-session capture evidence. No input, desktop switch or network.
//! Frame arrival wakes the reader; the only deadline bounds the experiment.

#[allow(dead_code)]
#[path = "../src/capture.rs"]
mod capture;
#[path = "../src/desktop_capture.rs"]
mod desktop_capture;
#[allow(dead_code)]
#[path = "../src/session.rs"]
mod session;

use std::{
    fs,
    io::BufWriter,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    },
    core::BOOL,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
    seconds: u64,
    #[arg(long, requires = "pid")]
    window: Option<usize>,
    #[arg(long, requires = "window")]
    pid: Option<u32>,
}

fn save_frame(frame: &capture::CapturedFrame, path: PathBuf) -> Result<Value> {
    let rgb: Vec<u8> = frame
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(
        json!({"width":frame.width,"height":frame.height,"timestamp_100ns":frame.timestamp_100ns,
        "sha256_bgra":format!("{:x}",Sha256::digest(&frame.bgra))}),
    )
}

fn window_frame(
    capture: &mut capture::WindowCapture,
    rx: &mpsc::Receiver<()>,
) -> Result<capture::CapturedFrame> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = capture.try_latest_frame()? {
            return Ok(frame);
        }
        ensure!(
            !capture.is_closed(),
            "APP capture closed during view switch"
        );
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("no APP frame within the experiment deadline")?;
    }
}

fn window_identity(hwnd: usize, expected_pid: u32) -> Result<Value> {
    let mut pid = 0;
    let tid = unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    ensure!(tid != 0 && pid == expected_pid, "APP HWND/PID changed");
    Ok(json!({"hwnd":hwnd,"pid":pid,"tid":tid}))
}

unsafe extern "system" fn enumerate(
    monitor: HMONITOR,
    _: HDC,
    rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let monitors = unsafe { &mut *(data.0 as *mut Vec<(HMONITOR, RECT)>) };
    monitors.push((monitor, unsafe { *rect }));
    true.into()
}

fn wgc(monitor: HMONITOR, rect: RECT, args: &Args, index: usize) -> Result<Value> {
    let (tx, rx) = mpsc::sync_channel(1);
    let mut capture = capture::WindowCapture::new_monitor_event_driven(monitor, 60, move || {
        let _ = tx.try_send(());
    })?;
    let began = Instant::now();
    let deadline = began + Duration::from_secs(args.seconds);
    let mut frames = Vec::new();
    let mut last = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || rx.recv_timeout(remaining).is_err() {
            break;
        }
        ensure!(!capture.is_closed(), "monitor capture closed");
        if let Some(frame) = capture.try_latest_frame()? {
            frames.push(json!({"timestamp_100ns":frame.timestamp_100ns,
                "received_ms":began.elapsed().as_secs_f64()*1000.0,
                "width":frame.width,"height":frame.height,
                "input_desktop":session::snapshot()["input_desktop"]}));
            if frames.len() == 1 {
                fs::write(
                    args.out.join(format!("monitor-{index}-ready.json")),
                    serde_json::to_vec(
                        &json!({"monitor":monitor.0 as usize,"pid":std::process::id()}),
                    )?,
                )?;
            }
            last = Some(frame);
        }
    }
    let frame = last.context("WGC returned no monitor image within the experiment deadline")?;
    let first = &frame.bgra[..4];
    let differing = frame
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3] != first[..3])
        .count();
    let rgb: Vec<u8> = frame
        .bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(args.out.join(format!("monitor-{index}-wgc.png")))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(json!({"backend":"wgc_monitor","monitor":monitor.0 as usize,
        "bounds":[rect.left,rect.top,rect.right,rect.bottom],"device":capture.device_kind(),
        "frame_count":frames.len(),"frames":frames,"pixels_different_from_first":differing,
        "usable_pixels":differing>0,"sha256_bgra":format!("{:x}",Sha256::digest(&frame.bgra)),
        "native_rate_control":capture.has_native_rate_control()}))
}

fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "dedicated VM only"
    );
    let args = Args::parse();
    ensure!(!args.out.exists(), "evidence directory must be new");
    fs::create_dir_all(&args.out)?;
    let before = session::snapshot();
    let mut app = if let (Some(hwnd), Some(pid)) = (args.window, args.pid) {
        let identity = window_identity(hwnd, pid)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let mut capture =
            capture::WindowCapture::new_event_driven(HWND(hwnd as *mut _), true, move || {
                let _ = tx.try_send(());
            })?;
        let first = window_frame(&mut capture, &rx)?;
        let image = save_frame(&first, args.out.join("app-before.png"))?;
        Some((capture, rx, json!({"before":identity,"image_before":image})))
    } else {
        None
    };
    let dxgi = desktop_capture::capture_pngs(&args.out.join("desktop"))?;
    let mut monitors: Vec<(HMONITOR, RECT)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enumerate),
            LPARAM((&mut monitors as *mut _) as isize),
        )
    }
    .ok()
    .context("enumerate desktop monitors")?;
    let results: Vec<Value> = monitors.into_iter().enumerate().map(|(i,(m,r))| {
        wgc(m,r,&args,i).unwrap_or_else(|e| json!({"backend":"wgc_monitor","monitor":m.0 as usize,"error":format!("{e:#}")}))
    }).collect();
    let app_report = if let Some((mut capture, rx, mut report)) = app.take() {
        let resumed = window_frame(&mut capture, &rx);
        report["after"] = window_identity(args.window.unwrap(), args.pid.unwrap())?;
        match resumed {
            Ok(frame) => {
                report["image_after"] = save_frame(&frame, args.out.join("app-after.png"))?
            }
            Err(error) => report["resume_error"] = json!(format!("{error:#}")),
        }
        report["same_capture_instance"] = json!(true);
        report
    } else {
        Value::Null
    };
    let report = json!({"scope":"whole_session_capture_only","before":before,
        "dxgi_gdi":dxgi,"wgc":results,"app_capture":app_report,"after":session::snapshot()});
    serde_json::to_writer_pretty(fs::File::create(args.out.join("result.json"))?, &report)?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
