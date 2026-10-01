//! Whole Unicode batch -> first verified remote glyph pixels, using frozen v6 wire.
//! This changes only the specified fixture through normal APP input. The lab
//! controller must back up/restore its text and selection. It does not exercise IME.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows_core::GUID;

#[path = "latency_support/socket_v6.rs"]
mod hyperv_socket;
#[path = "latency_support/pixels.rs"]
mod pixels;
#[path = "latency_support/wire_v6.rs"]
mod remote_wire;
use pixels::{PixelOracle, Rect};
use remote_wire::{InputEvent, KeyIdentity, Request, Response};

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    vm: String,
    #[arg(long)]
    service: String,
    #[arg(long)]
    token_file: PathBuf,
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: u64,
    #[arg(long)]
    template_png: PathBuf,
    #[arg(long, default_value = "19,79,140,104")]
    roi: String,
    /// Template caret rectangle, in left,top,right,bottom coordinates.
    #[arg(long, default_value = "133,79,134,104")]
    template_caret: String,
    #[arg(long, default_value = "Shortcut 中文")]
    text: String,
    #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(1..=100))]
    samples: u32,
    #[arg(long, default_value_t = 4000)]
    timeout_ms: u64,
    #[arg(long)]
    out: PathBuf,
}

struct Frame {
    response: Response,
    pixels: Vec<u8>,
    received: Instant,
}
struct Connection {
    stream: hyperv_socket::HyperVStream,
    seq: u64,
    pid: u32,
    hwnd: u64,
}
impl Connection {
    fn connect(args: &Arguments) -> Result<Self> {
        let mut stream = hyperv_socket::HyperVStream::connect(
            GUID::try_from(args.vm.as_str())?,
            GUID::try_from(args.service.as_str())?,
            Duration::from_secs(5),
        )?;
        stream.set_timeouts(Duration::from_millis(args.timeout_ms))?;
        remote_wire::write_hello(&mut stream, fs::read_to_string(&args.token_file)?.trim())?;
        Ok(Self {
            stream,
            seq: 0,
            pid: args.pid,
            hwnd: args.hwnd,
        })
    }
    fn poll(&mut self, events: Vec<InputEvent>) -> Result<Frame> {
        self.seq += 1;
        let count = events.len();
        remote_wire::write_request(
            &mut self.stream,
            &Request {
                seq: self.seq,
                events,
            },
        )?;
        let (response, pixels) = remote_wire::read_response(&mut self.stream)?;
        let received = Instant::now();
        ensure!(
            response.seq == self.seq
                && response.source_pid == self.pid
                && response.source_hwnd == self.hwnd,
            "response sequence/source identity mismatch"
        );
        ensure!(
            response.input_results.len() == count
                && response.input_results.iter().all(|ack| ack.accepted),
            "input rejected: {:?}",
            response.input_results
        );
        ensure!(
            response.keyboard_state.synchronized && response.keyboard_state.pressed.is_empty(),
            "keyboard must be synchronized and unheld after each benchmark batch"
        );
        Ok(Frame {
            response,
            pixels,
            received,
        })
    }
}
fn caret(frame: &Frame) -> Option<Rect> {
    frame
        .response
        .caret
        .filter(|c| c.x >= 0 && c.y >= 0 && c.width <= 4)
        .map(|c| Rect {
            left: c.x as u32,
            top: c.y as u32,
            right: c.x as u32 + c.width,
            bottom: c.y as u32 + c.height,
        })
}
fn key(vk: u16, scan: u16, down: bool) -> InputEvent {
    InputEvent::KeyEvent {
        epoch: 1,
        key: KeyIdentity {
            virtual_key: vk,
            scan_code: scan,
            extended: false,
        },
        down,
        repeat: false,
        repeat_count: 1,
        system: false,
    }
}
fn clear(connection: &mut Connection, oracle: &PixelOracle, timeout: Duration) -> Result<u64> {
    let started = Instant::now();
    let mut frame = connection.poll(vec![
        key(0xa2, 0x1d, true),
        key(0x41, 0x1e, true),
        key(0x41, 0x1e, false),
        key(0xa2, 0x1d, false),
        key(0x08, 0x0e, true),
        key(0x08, 0x0e, false),
    ])?;
    loop {
        if oracle.is_blank(
            frame.response.width,
            frame.response.height,
            &frame.pixels,
            caret(&frame),
        ) {
            return Ok(frame.response.frame_id);
        }
        ensure!(
            started.elapsed() < timeout,
            "empty EDIT pixels were not confirmed; last status {}",
            frame.response.status
        );
        frame = connection.poll(vec![])?;
    }
}
fn save_png(path: &std::path::Path, frame: &Frame) -> Result<()> {
    let mut rgba = frame.pixels.clone();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    let mut encoder = png::Encoder::new(
        fs::File::create(path)?,
        frame.response.width,
        frame.response.height,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    Ok(())
}
fn summary(samples: &[Value]) -> Value {
    let mut ms = samples
        .iter()
        .filter_map(|s| s["send_to_verified_pixels_ms"].as_f64())
        .collect::<Vec<_>>();
    ms.sort_by(f64::total_cmp);
    if ms.is_empty() {
        return Value::Null;
    }
    let quantile = |q: f64| {
        ms[((ms.len() as f64 * q).ceil() as usize)
            .saturating_sub(1)
            .min(ms.len() - 1)]
    };
    json!({"count":ms.len(),"min_ms":ms[0],"median_ms":quantile(0.5),"p95_ms":quantile(0.95),"max_ms":ms[ms.len()-1],"mean_ms":ms.iter().sum::<f64>()/ms.len() as f64})
}
fn run(args: Arguments) -> Result<()> {
    ensure!(!args.out.exists(), "choose a new output directory");
    fs::create_dir_all(&args.out)?;
    let oracle = PixelOracle::from_png(
        &args.template_png,
        Rect::parse(&args.roi)?,
        Some(Rect::parse(&args.template_caret)?),
    )?;
    let units = args.text.encode_utf16().collect::<Vec<_>>();
    ensure!(
        !units.is_empty() && units.len() <= 32 && units.iter().all(|unit| *unit >= 32),
        "benchmark text must fit one GUI-sized batch"
    );
    let mut report = json!({"schema_version":1,"protocol":"anyremote-app-demo-v6","kind":"unicode_batch_to_verified_glyph_pixels",
        "success":false,"local_ime_exercised":false,"gui_queue_exercised":false,"client_paint_measured":false,
        "source_pid":args.pid,"source_hwnd":args.hwnd,"text":args.text,"utf16_units":units.len(),
        "template_png":args.template_png,"roi":oracle.roi,"template_dark_pixels":oracle.dark_pixels(),
        "clock":"client process monotonic Instant; no cross-machine or WGC source timestamp subtraction",
        "scope":"single whole-text request until first received frame whose full glyph ROI matches the calibrated template",
        "diagnostic_png_in_timed_path":false,"host_v6_diagnostic_overhead_retained":true,
        "fixture_restoration":"external lab controller owns original text/selection restoration; benchmark leaves EDIT empty on success",
        "samples":[]});
    let mut evidence = None;
    let result = (|| -> Result<()> {
        let mut connection = Connection::connect(&args)?;
        let attempt = (|| -> Result<()> {
            connection.poll(vec![InputEvent::KeyboardReset { epoch: 1 }])?;
            let timeout = Duration::from_millis(args.timeout_ms);
            for index in 0..args.samples {
                let baseline_id = clear(&mut connection, &oracle, timeout)?;
                let started = Instant::now();
                let mut frame = connection.poll(
                    units
                        .iter()
                        .map(|unit| InputEvent::Text { utf16: *unit })
                        .collect(),
                )?;
                let ack_ms = frame.received.duration_since(started).as_secs_f64() * 1000.0;
                let input_seq = frame.response.seq;
                let mut examined = 0;
                loop {
                    examined += u64::from(frame.response.width > 0);
                    if frame.response.frame_id > baseline_id
                        && oracle.matches(
                            frame.response.width,
                            frame.response.height,
                            &frame.pixels,
                            caret(&frame),
                        )
                    {
                        let elapsed = frame.received.duration_since(started).as_secs_f64() * 1000.0;
                        report["samples"].as_array_mut().unwrap().push(json!({"index":index,"input_seq":input_seq,
                            "ack_received_ms":ack_ms,"send_to_verified_pixels_ms":elapsed,"verified_seq":frame.response.seq,
                            "verified_frame_id":frame.response.frame_id,"baseline_frame_id":baseline_id,"frames_examined":examined,
                            "width":frame.response.width,"height":frame.response.height}));
                        evidence = Some(frame);
                        break;
                    }
                    if started.elapsed() >= timeout {
                        report["failed_sample"] = json!({"index":index,"input_seq":input_seq,"ack_received_ms":ack_ms,"elapsed_ms":started.elapsed().as_secs_f64()*1000.0,"frames_examined":examined,"last_status":frame.response.status});
                        anyhow::bail!(
                            "full expected glyph pixels were not confirmed within timeout"
                        );
                    }
                    frame = connection.poll(vec![])?;
                }
            }
            clear(&mut connection, &oracle, timeout)?;
            report["success"] = json!(true);
            Ok(())
        })();
        let cleanup = connection.poll(vec![InputEvent::KeyboardReset { epoch: 2 }]);
        report["keyboard_cleanup_acknowledged"] = json!(cleanup.is_ok());
        attempt
    })();
    if let Err(error) = &result {
        report["error"] = json!(format!("{error:#}"));
    }
    report["summary"] = summary(report["samples"].as_array().unwrap());
    if let Some(frame) = evidence {
        save_png(&args.out.join("last-verified-frame.png"), &frame)?;
    }
    fs::write(
        args.out.join("latency.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    println!("{}", serde_json::to_string_pretty(&report["summary"])?);
    result
}
fn main() -> Result<()> {
    run(Arguments::parse()).context("v6 glyph latency benchmark")
}
