use crate::{client::Wake, framing::Frame, transport::monotonic_ns};
use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, DevicePolicy, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, Decoder, DecoderOptions, EncodedFrame, ErrorKind, FrameTiming,
    StreamDescription, Wait,
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC;

#[derive(Clone)]
pub(super) struct Journal {
    file: Arc<Mutex<File>>,
    start: Instant,
}
impl Journal {
    pub fn new(directory: &Path, name: &str) -> Result<Self> {
        fs::create_dir_all(directory)?;
        Ok(Self {
            file: Arc::new(Mutex::new(File::create_new(directory.join(name))?)),
            start: Instant::now(),
        })
    }
    pub fn elapsed_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
    pub fn record(&self, mut value: Value) -> Result<()> {
        value["local_elapsed_us"] = json!(self.elapsed_us());
        value["client_monotonic_ns"] = json!(monotonic_ns());
        let mut file = self.file.lock().unwrap();
        serde_json::to_writer(&mut *file, &value)?;
        file.write_all(b"\n")?;
        Ok(())
    }
}

pub(super) fn packet(meta: &Value, payload: Vec<u8>) -> Result<EncodedFrame> {
    let u32_field = |name: &str| -> Result<u32> {
        Ok(u32::try_from(
            meta[name]
                .as_u64()
                .with_context(|| format!("missing {name}"))?,
        )?)
    };
    ensure!(meta["codec"] == "h264", "expected H.264 codec");
    ensure!(
        payload.len() <= 16 * 1024 * 1024,
        "access unit exceeds 16 MiB"
    );
    let description = StreamDescription {
        stream_id: 1,
        generation: meta["codec_generation"]
            .as_u64()
            .context("missing codec_generation")?,
        size: [u32_field("width")?, u32_field("height")?],
    };
    ensure!(
        description.coded_size()? == [u32_field("coded_width")?, u32_field("coded_height")?],
        "coded extent does not match public decoder alignment"
    );
    let rate = meta["frame_rate"]
        .as_array()
        .context("missing frame_rate")?;
    ensure!(rate.len() == 2, "frame_rate must have two entries");
    let packet = EncodedFrame::from_parts(
        description,
        meta["codec_sequence"]
            .as_u64()
            .context("missing codec_sequence")?,
        FrameTiming {
            timestamp_100ns: meta["pts_100ns"].as_i64().context("missing pts_100ns")?,
            duration_100ns: meta["duration_100ns"]
                .as_i64()
                .context("missing duration_100ns")?,
        },
        [
            u32::try_from(rate[0].as_u64().context("invalid frame_rate numerator")?)?,
            u32::try_from(rate[1].as_u64().context("invalid frame_rate denominator")?)?,
        ],
        payload,
        AlphaPlane::Opaque,
    )?;
    ensure!(
        meta["is_keyframe"].as_bool() == Some(packet.is_keyframe()),
        "is_keyframe disagrees with actual Annex B NALs"
    );
    Ok(packet)
}

fn describe(image: &Image) -> Value {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the owned image keeps its texture alive; desc is initialized output storage.
    unsafe {
        image.texture().GetDesc(&mut desc);
    }
    json!({"visible_size":image.size(),"origin":image.origin(),"format":format!("{:?}",image.format()),
        "texture_size":[desc.Width,desc.Height],"texture_format":desc.Format.0,"usage":desc.Usage.0,
        "cpu_access_flags":desc.CPUAccessFlags,"bind_flags":desc.BindFlags,"device_kind":format!("{:?}",image.device().kind()),
        "hardware_decode_proven":false})
}

fn load_packet(directory: &Path, meta: &Value) -> Result<EncodedFrame> {
    let path = directory.join(meta["file"].as_str().context("manifest row missing file")?);
    let mut payload = Vec::new();
    File::open(&path)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut payload)?;
    packet(meta, payload)
}

/// Only three metadata records are retained. Payloads are re-read one at a time
/// after the normal full-stream check, so input length does not grow memory use.
#[derive(Default)]
struct RecoveryFixture {
    first_idr: Option<Value>,
    gap_delta: Option<Value>,
    next_idr: Option<Value>,
}
impl RecoveryFixture {
    fn observe(&mut self, meta: &Value) {
        let Some(first) = self.first_idr.as_ref() else {
            if meta["is_keyframe"] == true {
                self.first_idr = Some(meta.clone());
            }
            return;
        };
        if self.next_idr.is_some() || first["codec_generation"] != meta["codec_generation"] {
            return;
        }
        if self.gap_delta.is_none() {
            if meta["is_keyframe"] == false
                && first["codec_sequence"]
                    .as_u64()
                    .and_then(|seq| seq.checked_add(1))
                    .zip(meta["codec_sequence"].as_u64())
                    .is_some_and(|(next, candidate)| candidate > next)
            {
                self.gap_delta = Some(meta.clone());
            }
        } else if meta["is_keyframe"] == true {
            self.next_idr = Some(meta.clone());
        }
    }
    fn check(self, device: Arc<Device>, directory: &Path, journal: &Journal) -> Result<bool> {
        let (Some(first), Some(gap), Some(next)) = (self.first_idr, self.gap_delta, self.next_idr)
        else {
            journal.record(json!({"event":"decode_recovery_check","stage":"skipped","recovery_checked":false,
                "reason":"manifest lacks first IDR, a nonconsecutive P frame, and a later IDR in the same generation"}))?;
            return Ok(false);
        };
        let mut decoder = Decoder::new(device, DecoderOptions::default())?;
        let cancellation = Cancellation::new()?;
        for (stage, meta, missing_expected) in [
            ("initial_idr", first, false),
            ("gap_rejected", gap, true),
            ("recovered_idr", next, false),
        ] {
            let packet = load_packet(directory, &meta)?;
            let started = Instant::now();
            let result = decoder.decode(
                &packet,
                Wait {
                    deadline: Instant::now() + Duration::from_secs(5),
                    cancellation: &cancellation,
                },
            );
            match result {
                Ok(frame) => {
                    journal.record(json!({"event":"decode_recovery_check","stage":stage,"passed":!missing_expected,
                        "codec_generation":packet.description().generation,"codec_sequence":packet.sequence(),
                        "actual":"decoded","expected":if missing_expected {"MissingKeyframe"} else {"decoded"},
                        "decode_us":started.elapsed().as_micros() as u64,"backend_name":decoder.backend_name(),"surface":describe(frame.image())}))?;
                    ensure!(
                        !missing_expected,
                        "nonconsecutive P frame unexpectedly decoded during recovery check"
                    );
                    ensure!(
                        frame.sequence() == packet.sequence()
                            && frame.timing() == packet.timing()
                            && frame.image().size() == packet.description().size,
                        "recovery output identity or size changed"
                    );
                }
                Err(error) => {
                    let passed = missing_expected && error.kind() == ErrorKind::MissingKeyframe;
                    journal.record(json!({"event":"decode_recovery_check","stage":stage,"passed":passed,
                        "codec_generation":packet.description().generation,"codec_sequence":packet.sequence(),
                        "kind":format!("{:?}",error.kind()),"error":error.to_string(),
                        "decode_us":started.elapsed().as_micros() as u64}))?;
                    if !passed {
                        return Err(error.into());
                    }
                }
            }
        }
        journal.record(json!({"event":"decode_recovery_check","stage":"complete","recovery_checked":true,"passed":true}))?;
        Ok(true)
    }
}

pub(super) fn check(manifest: PathBuf, output_dir: PathBuf) -> Result<()> {
    let journal = Journal::new(&output_dir, "decode.jsonl")?;
    let device = Device::new(DevicePolicy::Hardware)?;
    let mut decoder = Decoder::new(device.clone(), DecoderOptions::default())?;
    let cancellation = Cancellation::new()?;
    let directory = manifest.parent().context("manifest has no parent")?;
    let mut reader = BufReader::new(File::open(&manifest)?);
    let mut count = 0u64;
    let mut sampled = false;
    let mut recovery_fixture = RecoveryFixture::default();
    loop {
        let mut line = String::new();
        let bytes = reader.by_ref().take(64 * 1024 + 1).read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        ensure!(bytes <= 64 * 1024, "manifest row exceeds 64 KiB");
        if line.trim().is_empty() {
            continue;
        }
        let meta: Value = serde_json::from_str(&line)?;
        let packet = load_packet(directory, &meta)?;
        let decode_start_ns = monotonic_ns();
        let started = Instant::now();
        let frame = match decoder.decode(
            &packet,
            Wait {
                deadline: Instant::now() + Duration::from_secs(5),
                cancellation: &cancellation,
            },
        ) {
            Ok(frame) => frame,
            Err(error) => {
                journal.record(json!({"event":"decode_error","codec_sequence":packet.sequence(),"kind":format!("{:?}",error.kind()),"error":error.to_string()}))?;
                return Err(error.into());
            }
        };
        let decode_end_ns = monotonic_ns();
        journal.record(json!({"event":"decoded","meta":meta,"decode_start_ns":decode_start_ns,"decode_end_ns":decode_end_ns,"codec_generation":packet.description().generation,"codec_sequence":packet.sequence(),
            "is_keyframe":packet.is_keyframe(),"bytes":packet.payload_len(),"decode_us":started.elapsed().as_micros() as u64,
            "backend_name":decoder.backend_name(),"surface":describe(frame.image())}))?;
        if !sampled && let Some(points) = meta["sample_points"].as_array() {
            ensure!(
                !points.is_empty() && points.len() <= 64,
                "sample needs 1..=64 points"
            );
            let size = frame.image().size();
            let pixels = frame.image().readback()?;
            let expected = meta["expected_bgra"]
                .as_array()
                .context("samples require expected_bgra")?;
            ensure!(
                points.len() == expected.len(),
                "sample point/color count mismatch"
            );
            let tolerance = meta["sample_tolerance"]
                .as_u64()
                .context("missing sample_tolerance")?;
            ensure!(tolerance <= 255, "invalid sample tolerance");
            let mut rows = Vec::new();
            let mut passed = true;
            for (point, color) in points.iter().zip(expected) {
                let x = point[0].as_u64().context("sample x")?;
                let y = point[1].as_u64().context("sample y")?;
                ensure!(
                    x < u64::from(size[0]) && y < u64::from(size[1]),
                    "sample outside visible extent"
                );
                let index = ((y * u64::from(size[0]) + x) * 4) as usize;
                let actual = &pixels[index..index + 4];
                let expected = color.as_array().context("expected BGRA")?;
                ensure!(expected.len() == 4, "expected four channels");
                let mut maximum = 0u64;
                for (actual, expected) in actual.iter().zip(expected) {
                    let expected = expected.as_u64().context("expected channel")?;
                    ensure!(expected <= 255, "expected channel out of range");
                    maximum = maximum.max(u64::from(*actual).abs_diff(expected));
                }
                passed &= maximum <= tolerance;
                rows.push(json!({"point":point,"expected_bgra":color,"actual_bgra":actual,"max_error":maximum}));
            }
            journal.record(json!({"event":"synthetic_readback","codec_sequence":packet.sequence(),"passed":passed,"tolerance":tolerance,"samples":rows,"scope":"one acceptance readback; never used by live presentation"}))?;
            ensure!(
                passed,
                "synthetic sample comparison failed (see decode.jsonl)"
            );
            sampled = true;
        }
        count += 1;
        recovery_fixture.observe(&meta);
    }
    ensure!(count > 0, "manifest contained no access units");
    let backend_name = decoder.backend_name().map(str::to_owned);
    drop(decoder);
    let recovery_checked = recovery_fixture.check(device, directory, &journal)?;
    journal.record(json!({"event":"decode_check_complete","frames":count,"sampled":sampled,"recovery_checked":recovery_checked,"backend_name":backend_name}))?;
    println!(
        "{}",
        json!({"frames":count,"sampled":sampled,"recovery_checked":recovery_checked,"output":output_dir,"backend_name":backend_name})
    );
    Ok(())
}

pub(super) struct Output {
    pub image: Image,
    pub meta: Value,
    pub decode_started_us: u64,
    pub decode_us: u64,
    pub decode_start_ns: u64,
    pub decode_end_ns: u64,
    /// The worker only publishes frames after an IDR established its current
    /// invalidation revision. This remains true if a later P replaces its slot.
    pub idr_chain_established: bool,
}
#[derive(Default)]
struct Slots {
    input: Option<Arc<Frame>>,
    output: Option<Output>,
    generation: Option<u64>,
    stop: bool,
    keyframe: bool,
    revision: u64,
    reset_requested: bool,
    error: Option<String>,
    last_decoded: Option<Value>,
}
impl Slots {
    fn invalidate(&mut self) {
        self.revision += 1;
        self.reset_requested = true;
        self.keyframe = true;
        self.output = None;
    }
    fn accept(&mut self, revision: u64, is_keyframe: bool) -> bool {
        if self.revision != revision {
            return false;
        }
        if is_keyframe {
            self.keyframe = false;
        }
        !self.keyframe
    }
}
pub(super) struct DecodeWorker {
    shared: Arc<(Mutex<Slots>, Condvar)>,
    cancellation: Cancellation,
    thread: Option<thread::JoinHandle<()>>,
}
impl DecodeWorker {
    pub fn new(device: Arc<Device>, journal: Journal, wake: Wake) -> Result<Self> {
        let shared = Arc::new((Mutex::new(Slots::default()), Condvar::new()));
        let inner = shared.clone();
        let cancellation = Cancellation::new()?;
        let cancel = cancellation.clone();
        let thread = thread::Builder::new()
            .name("mac-h264-decode".into())
            .spawn(move || {
                let result = worker_loop(device, &journal, &wake, &inner, &cancel);
                if let Err(error) = result {
                    inner.0.lock().unwrap().error = Some(format!("{error:#}"));
                    wake();
                }
            })?;
        Ok(Self {
            shared,
            cancellation,
            thread: Some(thread),
        })
    }
    pub fn offer(&self, frame: Arc<Frame>) {
        self.shared.0.lock().unwrap().input = Some(frame);
        self.shared.1.notify_one();
    }
    pub fn allow_generation(&self, generation: u64) {
        self.shared.0.lock().unwrap().generation = Some(generation);
        self.shared.1.notify_one();
    }
    pub fn take_output(&self) -> Option<Output> {
        self.shared.0.lock().unwrap().output.take()
    }
    pub fn needs_keyframe(&self) -> bool {
        self.shared.0.lock().unwrap().keyframe
    }
    pub fn invalidate(&self) {
        self.shared.0.lock().unwrap().invalidate();
        self.shared.1.notify_one();
    }
    pub fn loss_is_covered(&self, event: &Value) -> bool {
        loss_is_covered(event, self.shared.0.lock().unwrap().last_decoded.as_ref())
    }
    pub fn take_error(&self) -> Option<String> {
        self.shared.0.lock().unwrap().error.take()
    }
    pub fn stop(&mut self) {
        let _ = self.cancellation.cancel();
        self.shared.0.lock().unwrap().stop = true;
        self.shared.1.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for DecodeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn worker_loop(
    device: Arc<Device>,
    journal: &Journal,
    wake: &Wake,
    shared: &(Mutex<Slots>, Condvar),
    cancel: &Cancellation,
) -> Result<()> {
    // Decoder initializes and tears down Media Foundation/COM here, never
    // on the Win32 event thread. Driver calls are not hard-cancellable.
    let mut decoder = Decoder::new(device, DecoderOptions::default())?;
    loop {
        let (frame, revision, reset) = {
            let (lock, ready) = shared;
            let mut state = lock.lock().unwrap();
            while !state.stop && (state.input.is_none() || state.generation.is_none()) {
                state = ready.wait(state).unwrap();
            }
            if state.stop {
                break;
            }
            let frame = state.input.take().unwrap();
            if frame.meta["generation"]
                .as_u64()
                .is_none_or(|generation| generation < state.generation.unwrap())
            {
                continue;
            }
            (
                frame,
                state.revision,
                std::mem::take(&mut state.reset_requested),
            )
        };
        if reset {
            decoder.reset();
        }
        let packet = packet(&frame.meta, frame.payload.clone())?;
        let decode_started_us = journal.elapsed_us();
        let decode_start_ns = monotonic_ns();
        let started = Instant::now();
        let result = decoder.decode(
            &packet,
            Wait {
                deadline: Instant::now() + Duration::from_secs(3),
                cancellation: cancel,
            },
        );
        match result {
            Ok(decoded) => {
                let decode_end_ns = monotonic_ns();
                let decode_us = started.elapsed().as_micros() as u64;
                journal.record(json!({"event":"decoded","meta":frame.meta,"decode_start_ns":decode_start_ns,"decode_end_ns":decode_end_ns,
                    "codec_generation":packet.description().generation,"codec_sequence":packet.sequence(),"is_keyframe":packet.is_keyframe(),
                    "decode_started_us":decode_started_us,"decode_us":decode_us,"backend_name":decoder.backend_name(),"surface":describe(decoded.image())}))?;
                let mut state = shared.0.lock().unwrap();
                if state.accept(revision, packet.is_keyframe()) {
                    state.last_decoded = Some(frame.meta.clone());
                    state.output = Some(Output {
                        image: decoded.into_image(),
                        meta: frame.meta.clone(),
                        decode_started_us,
                        decode_us,
                        decode_start_ns,
                        decode_end_ns,
                        idr_chain_established: true,
                    });
                }
                drop(state);
                wake();
            }
            Err(error) if error.kind() == ErrorKind::MissingKeyframe => {
                journal.record(json!({"event":"idr_required","codec_generation":packet.description().generation,"codec_sequence":packet.sequence(),"error":error.to_string()}))?;
                // The public Decoder already reset its reference chain. Retain this
                // requirement across control ACKs until this revision decodes an IDR.
                let mut state = shared.0.lock().unwrap();
                if state.revision == revision {
                    state.keyframe = true;
                    state.output = None;
                }
                drop(state);
                wake();
            }
            Err(error) if error.kind() == ErrorKind::StaleFrame => {
                journal
                    .record(json!({"event":"stale_frame","codec_sequence":packet.sequence()}))?;
            }
            Err(error) if error.kind() == ErrorKind::Cancelled => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn loss_is_covered(event: &Value, last: Option<&Value>) -> bool {
    if event["codec"] == "jpeg" {
        return true;
    }
    let Some(last) = last else {
        return false;
    };
    let (Some(generation), Some(last_generation)) =
        (event["generation"].as_u64(), last["generation"].as_u64())
    else {
        return false;
    };
    if generation < last_generation {
        return true;
    }
    if generation != last_generation {
        return false;
    }
    let (Some(codec_generation), Some(last_codec_generation)) = (
        event["codec_generation"].as_u64(),
        last["codec_generation"].as_u64(),
    ) else {
        return false;
    };
    if codec_generation < last_codec_generation {
        return true;
    }
    if codec_generation != last_codec_generation {
        return false;
    }
    // The coalescer preserves the maximum sequence only when all batch members
    // are known and share a generation. Null never proves that a loss is old.
    let (Some(sequence), Some(last_sequence)) = (event["seq"].as_u64(), last["seq"].as_u64())
    else {
        return false;
    };
    sequence <= last_sequence
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loss_during_decode_rejects_late_idr_and_p_cannot_clear_recovery() {
        let mut slots = Slots::default();
        let old = slots.revision;
        slots.invalidate();
        assert!(!slots.accept(old, true));
        assert!(slots.keyframe);
        assert!(!slots.accept(slots.revision, false));
        assert!(slots.keyframe);
        assert!(slots.accept(slots.revision, true));
        assert!(!slots.keyframe);
        // Replacing the decoded IDR slot with its next P retains established-chain proof.
        assert!(slots.accept(slots.revision, false));
    }
    #[test]
    fn recovered_idr_covers_older_loss_but_unknown_coalesced_loss_still_recovers() {
        let last = json!({"generation":3,"codec_generation":2,"seq":40});
        assert!(loss_is_covered(
            &json!({"codec":"h264","generation":3,"codec_generation":2,"seq":39,"lost_count":4}),
            Some(&last)
        ));
        assert!(loss_is_covered(
            &json!({"codec":"h264","generation":2,"seq":90}),
            Some(&last)
        ));
        assert!(!loss_is_covered(
            &json!({"codec":null,"generation":3,"seq":null,"lost_count":4}),
            Some(&last)
        ));
        assert!(!loss_is_covered(
            &json!({"codec":"h264","generation":null,"seq":39}),
            Some(&last)
        ));
        assert!(!loss_is_covered(
            &json!({"codec":"h264","generation":3,"seq":41}),
            Some(&last)
        ));
    }
    #[test]
    fn metadata_cannot_claim_idr_or_different_coded_extent() {
        let mut meta = json!({"codec":"h264","codec_generation":1,"codec_sequence":1,"width":641,"height":359,"coded_width":656,"coded_height":368,"frame_rate":[30,1],"pts_100ns":0,"duration_100ns":333333,"is_keyframe":true});
        let p = vec![0, 0, 0, 1, 0x41, 1];
        assert!(packet(&meta, p.clone()).is_err());
        meta["is_keyframe"] = json!(false);
        assert!(packet(&meta, p.clone()).is_ok());
        meta["coded_width"] = json!(642);
        assert!(packet(&meta, p).is_err());
    }
}
