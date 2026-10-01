//! Offline oracle for the diagnostic viewer's recorded, actually painted frames.
//! PNG decoding is outside the measured commit/paint path. Missing or dropped
//! evidence produces pending/incomplete results, never an ACK-only success.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
#[path = "latency_support/pixels.rs"]
mod pixels;
use pixels::{PixelOracle, Rect};

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    trace: PathBuf,
    #[arg(long)]
    template_png: PathBuf,
    #[arg(long)]
    commit_id: String,
    #[arg(long, default_value = "19,79,140,104")]
    roi: String,
    #[arg(long, default_value = "133,79,134,104")]
    template_caret: String,
    #[arg(long)]
    expect_blank: bool,
    /// Optionally write one immutable result; stdout always contains the JSON.
    #[arg(long)]
    out: Option<PathBuf>,
}

fn run(args: &Arguments) -> Result<Value> {
    let oracle = PixelOracle::from_png(
        &args.template_png,
        Rect::parse(&args.roi)?,
        Some(Rect::parse(&args.template_caret)?),
    )?;
    let directory = args
        .trace
        .parent()
        .context("trace needs parent directory")?;
    let mut report = json!({"schema_version":1,"kind":"diagnostic_gui_queue_to_verified_glyph_paint","commit_id":args.commit_id,
        "success":false,"local_ime_exercised":false,"gui_queue_exercised":true,
        "display_measurement":"complete APP viewport BitBlt returned; monitor scanout is not measured",
        "expected_blank":args.expect_blank,"roi":oracle.roi,"clock":"client trace single-process monotonic microseconds",
        "png_decoding_is_offline":true});
    if !args.trace.exists() {
        report["pending_reason"] = json!("trace not created yet");
        return Ok(report);
    }
    let raw = fs::read_to_string(&args.trace)?;
    let mut events = Vec::new();
    for (index, line) in raw.split_terminator('\n').enumerate() {
        match serde_json::from_str::<Value>(line) {
            Ok(event) => events.push(event),
            Err(_) if !raw.ends_with('\n') && index == raw.lines().count() - 1 => {
                report["trace_has_incomplete_last_line"] = json!(true);
            }
            Err(error) => return Err(error).context("invalid complete trace line"),
        }
    }
    let mut session_dropped = 0;
    if let Ok(status) = fs::read_to_string(directory.join("client-status.json"))
        && let Ok(status) = serde_json::from_str::<Value>(&status)
    {
        session_dropped = status["diagnostic_records_dropped"].as_u64().unwrap_or(0);
        report["session_diagnostic_records_dropped"] = json!(session_dropped);
    }
    let commits = events
        .iter()
        .filter(|e| e["event"] == "commit_enqueue" && e["commit_id"] == args.commit_id)
        .collect::<Vec<_>>();
    ensure!(
        commits.len() <= 1,
        "commit_id was reused; cannot attribute timing"
    );
    let Some(commit) = commits.first() else {
        report["pending_reason"] = json!("commit trace not flushed yet");
        return Ok(report);
    };
    ensure!(
        commit["accepted"].as_bool() == Some(true),
        "diagnostic commit was rejected"
    );
    let start = commit["entry_us"]
        .as_u64()
        .context("commit entry timestamp absent")?;
    let loss_start = commit["evidence_dropped_start"].as_u64();
    if loss_start.is_none() && session_dropped > 0 {
        // Older traces lack interval counters, so cumulative loss cannot be
        // attributed safely to before or after this diagnostic transaction.
        report["diagnostic_records_dropped"] = json!(session_dropped);
        report["pending_reason"] =
            json!("legacy trace has evidence loss without interval counters");
        return Ok(report);
    }
    let source = (
        commit["source_pid"].as_u64(),
        commit["source_hwnd"].as_u64(),
    );
    let belongs = |event: &&Value| {
        event["commit_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == &args.commit_id))
    };
    let send = events
        .iter()
        .filter(|e| e["event"] == "input_send_started")
        .find(belongs);
    let Some(send) = send else {
        report["pending_reason"] = json!("commit not sent yet");
        return Ok(report);
    };
    let send_us = send["t_us"].as_u64().context("send timestamp absent")?;
    let ack = events
        .iter()
        .filter(|e| e["event"] == "input_ack")
        .find(belongs);
    let Some(ack) = ack else {
        report["pending_reason"] = json!("input ACK evidence not flushed yet");
        return Ok(report);
    };
    ensure!(
        ack["accepted"].as_array().is_some_and(
            |results| !results.is_empty() && results.iter().all(|r| r["accepted"] == true)
        ),
        "remote rejected diagnostic batch"
    );
    let mut paints = events
        .iter()
        .filter(|e| e["event"] == "frame_painted" && e["commit_id"] == args.commit_id)
        .collect::<Vec<_>>();
    paints.sort_by_key(|paint| paint["t_us"].as_u64());
    for paint in paints {
        if (paint["source_pid"].as_u64(), paint["source_hwnd"].as_u64()) != source {
            continue;
        }
        let Some(received) = paint["frame_received_us"].as_u64() else {
            continue;
        };
        if received < send_us {
            continue;
        }
        if let Some(loss_start) = loss_start {
            let loss_before = paint["evidence_dropped_before"]
                .as_u64()
                .context("paint evidence loss counter absent")?;
            let lost = loss_before
                .checked_sub(loss_start)
                .context("evidence loss counter decreased")?;
            report["diagnostic_records_dropped"] = json!(lost);
            if lost > 0 {
                report["pending_reason"] =
                    json!("diagnostic evidence was lost after commit and before this paint");
                return Ok(report);
            }
        }
        // The asynchronous status file can lag the trace. Reject an earlier
        // unrecorded paint here as well: a later matching image cannot prove
        // when the glyphs first became visible.
        if paint["image_dropped"] == true || paint.get("image_error").is_some() {
            report["diagnostic_records_dropped"] = json!(1);
            report["pending_reason"] = json!(
                "a painted frame has missing image evidence; first-frame timing is unverified"
            );
            report["missing_image_frame_id"] = paint["frame_id"].clone();
            return Ok(report);
        }
        let Some(name) = paint["image"].as_str() else {
            continue;
        };
        let relative = std::path::Path::new(name);
        ensure!(
            relative.components().count() == 1 && !relative.is_absolute(),
            "paint image must be a local filename"
        );
        let path = directory.join(relative);
        if !path.exists() {
            continue;
        }
        let (width, height, bgra) = if paint["image_format"] == "bgra8" {
            let width = paint["width"].as_u64().context("BGRA width absent")?;
            let height = paint["height"].as_u64().context("BGRA height absent")?;
            ensure!(
                width == u64::from(oracle.width) && height == u64::from(oracle.height),
                "recorded frame dimensions differ from benchmark template"
            );
            let bgra = fs::read(&path)?;
            ensure!(
                bgra.len() == width as usize * height as usize * 4,
                "recorded BGRA byte count is invalid"
            );
            (width as u32, height as u32, bgra)
        } else {
            pixels::read_png(&path)?
        };
        let matches = if args.expect_blank {
            oracle.is_blank(
                width,
                height,
                &bgra,
                Some(Rect {
                    left: 19,
                    top: 79,
                    right: 20,
                    bottom: 104,
                }),
            )
        } else {
            oracle.matches(width, height, &bgra, None)
        };
        if !matches {
            continue;
        }
        let painted = paint["t_us"].as_u64().context("paint timestamp absent")?;
        ensure!(
            start <= send_us && send_us <= received && received <= painted,
            "nonmonotonic client trace timestamps"
        );
        report["success"] = json!(true);
        report["commit_entry_us"] = json!(start);
        report["input_seq"] = send["seq"].clone();
        report["verified_frame_id"] = paint["frame_id"].clone();
        report["verified_image"] = json!(path);
        report["queue_ms"] = json!((send_us - start) as f64 / 1000.0);
        report["commit_to_verified_pixels_ms"] = json!((received - start) as f64 / 1000.0);
        report["commit_to_verified_paint_ms"] = json!((painted - start) as f64 / 1000.0);
        report["pixels_to_paint_ms"] = json!((painted - received) as f64 / 1000.0);
        report["ack_host_timing"] = ack["host_timing"].clone();
        return Ok(report);
    }
    report["pending_reason"] =
        json!("no complete matching glyph frame has verified paint evidence yet");
    Ok(report)
}
fn main() -> Result<()> {
    let args = Arguments::parse();
    let report = run(&args)?;
    let text = serde_json::to_string_pretty(&report)?;
    if let Some(path) = &args.out {
        ensure!(!path.exists(), "report already exists");
        fs::write(path, &text)?;
    }
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Evidence {
        root: PathBuf,
        args: Arguments,
        events: Vec<Value>,
    }
    impl Evidence {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "anyremote-latency-report-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let template = root.join("template.png");
            let mut encoder = png::Encoder::new(fs::File::create(&template).unwrap(), 8, 8);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let pixels = [0, 0, 0, 255].repeat(64);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&pixels)
                .unwrap();
            fs::write(root.join("paint.bgra"), pixels).unwrap();
            fs::write(
                root.join("client-status.json"),
                r#"{"diagnostic_records_dropped":9}"#,
            )
            .unwrap();
            let args = Arguments {
                trace: root.join("client-trace.jsonl"),
                template_png: template,
                commit_id: "test".into(),
                roi: "0,0,8,8".into(),
                template_caret: "7,7,8,8".into(),
                expect_blank: false,
                out: None,
            };
            let events = vec![
                json!({"event":"commit_enqueue","commit_id":"test","accepted":true,"entry_us":100,"source_pid":1,"source_hwnd":2,"evidence_dropped_start":7}),
                json!({"event":"input_send_started","seq":3,"commit_ids":["test"],"t_us":150}),
                json!({"event":"input_ack","seq":3,"commit_ids":["test"],"accepted":[{"accepted":true}],"t_us":180}),
                json!({"event":"frame_painted","commit_id":"test","source_pid":1,"source_hwnd":2,"frame_id":4,"frame_received_us":200,"t_us":250,"evidence_dropped_before":7,"image":"paint.bgra","image_format":"bgra8","width":8,"height":8}),
            ];
            Self { root, args, events }
        }
        fn report(&self) -> Value {
            let trace = self
                .events
                .iter()
                .map(|event| format!("{event}\n"))
                .collect::<String>();
            fs::write(&self.args.trace, trace).unwrap();
            run(&self.args).unwrap()
        }
    }
    impl Drop for Evidence {
        fn drop(&mut self) {
            for file in [
                "template.png",
                "paint.bgra",
                "client-status.json",
                "client-trace.jsonl",
            ] {
                let _ = fs::remove_file(self.root.join(file));
            }
            let _ = fs::remove_dir(&self.root);
        }
    }
    #[test]
    fn loss_outside_commit_to_verified_paint_does_not_invalidate_evidence() {
        let evidence = Evidence::new();
        let report = evidence.report();
        assert_eq!(report["success"], true);
        assert_eq!(report["diagnostic_records_dropped"], 0);
        assert_eq!(report["commit_to_verified_paint_ms"], 0.15);
    }
    #[test]
    fn missing_trace_inside_interval_cannot_use_a_later_matching_frame() {
        let mut evidence = Evidence::new();
        evidence.events[3]["evidence_dropped_before"] = json!(8);
        let report = evidence.report();
        assert_eq!(report["success"], false);
        assert_eq!(report["diagnostic_records_dropped"], 1);
    }
    #[test]
    fn missing_image_before_matching_frame_prevents_false_first_paint_claim() {
        let mut evidence = Evidence::new();
        let mut dropped = evidence.events[3].clone();
        dropped["t_us"] = json!(220);
        dropped["image_dropped"] = json!(true);
        dropped.as_object_mut().unwrap().remove("image");
        evidence.events.insert(3, dropped);
        let report = evidence.report();
        assert_eq!(report["success"], false);
        assert_eq!(report["diagnostic_records_dropped"], 1);
    }
}
