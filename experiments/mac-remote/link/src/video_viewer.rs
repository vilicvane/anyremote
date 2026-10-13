//! Independent H.264/D3D11 acceptance window. The JPEG/IME viewer remains separate.
use crate::{client::Client, identity::Identity, ownership::Ownership};
use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_graphics::{Device, DevicePolicy};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

mod decode;
mod recovery;
mod window;
use decode::{DecodeWorker, Journal};
use recovery::Recovery;
use window::{Event, Presenter, Window};

/// No window, capture, network connection, or input injection is created.
/// The optional first-frame readback is an acceptance measurement, not presentation.
pub fn decode_check(manifest: PathBuf, output_dir: PathBuf) -> Result<()> {
    decode::check(manifest, output_dir)
}

/// Attach capture only. F6 explicitly claims foreground-session input; F8 activates
/// the target only after that claim. F7/focus loss/close release input.
/// A zero duration keeps the viewer open until the user closes it; request and
/// recovery deadlines still apply. Positive durations bound unattended samples.
pub fn run(
    address: SocketAddr,
    identity: PathBuf,
    pid: i64,
    window_id: u64,
    output_dir: PathBuf,
    duration_seconds: u64,
) -> Result<()> {
    ensure!(
        pid > 0 && window_id > 0,
        "positive target PID/window ID required"
    );
    ensure!(
        duration_seconds <= 3600,
        "duration must be 0 (until user closes) or 1..=3600 seconds"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = run_inner(
        &runtime,
        address,
        identity,
        pid,
        window_id,
        output_dir,
        duration_seconds,
    );
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

fn run_inner(
    runtime: &tokio::runtime::Runtime,
    address: SocketAddr,
    identity: PathBuf,
    pid: i64,
    window_id: u64,
    output_dir: PathBuf,
    duration_seconds: u64,
) -> Result<()> {
    let journal = Journal::new(&output_dir, "video.jsonl")?;
    let device = Device::new(DevicePolicy::Hardware)?;
    let window = Window::new()?;
    let wake = window.wake();
    let client = runtime.block_on(Client::connect(
        address,
        &Identity::load(&identity)?,
        wake.clone(),
    ))?;
    let worker = DecodeWorker::new(device.clone(), journal.clone(), wake)?;
    let mut state = Session {
        client,
        journal,
        owner: Ownership::default(),
        pending: HashMap::new(),
        next_id: 1,
        held_keys: BTreeSet::new(),
        held_buttons: BTreeSet::new(),
        mapping: None,
        attach_generation: None,
        pid,
        window_id,
        worker,
        presenter: Presenter::new(device, window.hwnd(), [1, 1])?,
        recovery: Recovery::awaiting_first_frame(Instant::now()),
    };
    state.journal.record(
        json!({"event":"viewer_started","pid":pid,"window_id":window_id,
        "duration_seconds":duration_seconds,"duration_mode":if duration_seconds==0 {"until_user_close"} else {"bounded_run"},
        "input_route":"session","ctrl_maps_to":"command",
        "ime":false,"presentation":"D3D11 GPU copy to DXGI flip swapchain; no readback",
        "timing_scope":"local CPU decode/copy-submit/Present-return; not visible-screen latency"}),
    )?;
    state.send(
        json!({"op":"attach","pid":pid,"window_id":window_id,"mode":"window","codec":"h264"}),
    )?;
    state.send(json!({"op":"status"}))?;
    // Three immediate RTT/clock-bound samples; no periodic telemetry timer.
    for _ in 0..3 {
        state.send(json!({"op":"ping"}))?;
    }
    let deadline =
        (duration_seconds > 0).then(|| Instant::now() + Duration::from_secs(duration_seconds));
    let result = (|| -> Result<()> {
        loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            for event in window.drain()? {
                if matches!(event, Event::Close) {
                    return Ok(());
                }
                state.input(event, &window)?;
            }
            state.poll(&window)?;
            if state.client.is_closed() {
                bail!("QUIC link closed");
            }
            let pending_deadline = state
                .pending
                .values()
                .map(|(_, sent)| *sent + Duration::from_secs(10))
                .min();
            let recovery_deadline = state.recovery.next_deadline(state.keyframe_pending());
            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                break;
            }
            ensure!(
                pending_deadline.is_none_or(|deadline| now < deadline),
                "control reply deadline expired"
            );
            let next = [deadline, pending_deadline, recovery_deadline]
                .into_iter()
                .flatten()
                .min();
            window.wait(next.map(|deadline| deadline.saturating_duration_since(now)))?;
        }
        Ok(())
    })();
    let _ = state.release("viewer exit");
    state.client.close();
    state.worker.stop();
    state.journal.record(
        json!({"event":"viewer_stopped","error":result.as_ref().err().map(|e|format!("{e:#}")),
        "received_frames":state.client.received_frame_count()}),
    )?;
    result
}

struct Session {
    client: Client,
    journal: Journal,
    owner: Ownership,
    pending: HashMap<u64, (String, Instant)>,
    next_id: u64,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<u8>,
    mapping: Option<Value>,
    attach_generation: Option<u64>,
    pid: i64,
    window_id: u64,
    worker: DecodeWorker,
    presenter: Presenter,
    recovery: Recovery,
}

impl Session {
    fn keyframe_pending(&self) -> bool {
        self.pending
            .values()
            .any(|(op, _)| op == "request_keyframe")
    }
    fn send(&mut self, mut request: Value) -> Result<()> {
        ensure!(
            self.pending.len() < 128,
            "control queue full; close to release input"
        );
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = json!(id);
        let op = request["op"]
            .as_str()
            .context("request op missing")?
            .to_owned();
        self.client.send(request)?;
        self.pending.insert(id, (op, Instant::now()));
        Ok(())
    }
    fn release(&mut self, reason: &str) -> Result<()> {
        self.owner.revoke();
        self.held_keys.clear();
        self.held_buttons.clear();
        self.journal
            .record(json!({"event":"viewer_release","reason":reason}))?;
        self.send(json!({"op":"release"}))
    }
    fn key(&mut self, code: u16, down: bool, repeat: bool) -> Result<()> {
        let Some(epoch) = self.owner.epoch else {
            return Ok(());
        };
        if down {
            if repeat && !self.held_keys.contains(&code) {
                return Ok(());
            }
            if !repeat && !self.held_keys.insert(code) {
                return Ok(());
            }
        } else if !self.held_keys.remove(&code) {
            return Ok(());
        }
        self.send(
            json!({"op":"key","keycodeMac":code,"down":down,"repeat":down&&repeat,"epoch":epoch}),
        )
    }
    fn input(&mut self, event: Event, window: &Window) -> Result<()> {
        match event {
            Event::Redraw => {
                if let Some(times) = self.presenter.redraw()? {
                    self.journal.record(json!({"event":"redraw_return","present_start_ns":times.present_start_ns,
                        "present_end_ns":times.present_end_ns,"present_hr":times.hresult,"visible_time_known":false}))?;
                }
            }
            Event::Key {
                virtual_key,
                scan,
                extended,
                down,
                repeat,
            } => {
                match virtual_key {
                    0x75 if down && !repeat => {
                        // F6
                        if let Some(generation) = self.owner.begin_claim() {
                            self.send(json!({"op":"claim","control_generation":generation,"input_route":"session"}))?;
                        }
                    }
                    0x76 if down && !repeat => self.release("F7")?,
                    0x77 if down && !repeat => {
                        if let Some(epoch) = self.owner.epoch {
                            self.send(json!({"op":"activate","epoch":epoch}))?;
                        }
                    }
                    0x75..=0x77 => (),
                    _ => {
                        if let Some(code) = window::mac_key(virtual_key, scan, extended) {
                            self.key(code, down, repeat)?;
                        }
                    }
                }
            }
            Event::Focus(false) | Event::CaptureLost | Event::Overflow => {
                self.release("local focus/capture/queue lost")?
            }
            Event::Move(point) => self.pointer("move", 0, point, window)?,
            Event::Button(point, button, down) => {
                if self.owner.epoch.is_none() {
                    return Ok(());
                }
                if down {
                    self.held_buttons.insert(button);
                } else if !self.held_buttons.remove(&button) {
                    return Ok(());
                }
                self.pointer(if down { "down" } else { "up" }, button, point, window)?;
            }
            Event::Wheel(point, delta, horizontal) => {
                if let Some((epoch, mapping_id, x, y)) = self.coordinates(point, window)? {
                    let amount = -f64::from(delta) / 120.0 * 40.0;
                    self.send(json!({"op":"scroll","epoch":epoch,"mapping_id":mapping_id,"x":x,"y":y,
                        "dx":if horizontal { amount } else { 0.0 },"dy":if horizontal { 0.0 } else { amount }}))?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    fn coordinates(
        &self,
        point: [i32; 2],
        window: &Window,
    ) -> Result<Option<(u64, u64, f64, f64)>> {
        let Some(epoch) = self.owner.epoch else {
            return Ok(None);
        };
        let Some(meta) = &self.mapping else {
            return Ok(None);
        };
        let client_size = window.size()?;
        let Some([x, y]) = window::map_point(
            point,
            client_size,
            [
                meta["width"].as_u64().unwrap() as u32,
                meta["height"].as_u64().unwrap() as u32,
            ],
        ) else {
            return Ok(None);
        };
        Ok(Some((
            epoch,
            meta["mapping_id"].as_u64().context("missing mapping ID")?,
            x,
            y,
        )))
    }
    fn pointer(
        &mut self,
        action: &str,
        button: u8,
        point: [i32; 2],
        window: &Window,
    ) -> Result<()> {
        if let Some((epoch, mapping_id, x, y)) = self.coordinates(point, window)? {
            self.send(json!({"op":"pointer","action":action,"button":button,"epoch":epoch,"mapping_id":mapping_id,"x":x,"y":y}))?;
        }
        Ok(())
    }
    fn poll(&mut self, window: &Window) -> Result<()> {
        for _ in 0..128 {
            let Ok(event) = self.client.events.try_recv() else {
                break;
            };
            self.journal
                .record(json!({"event":"control","message":event}))?;
            if event["event"] == "media_loss" && !self.worker.loss_is_covered(&event) {
                self.worker.invalidate();
                self.recovery.lost(Instant::now());
            }
            if let Some(generation) = event["control_generation"]
                .as_u64()
                .or_else(|| event["result"]["control_generation"].as_u64())
            {
                if self.owner.generation.is_some_and(|old| old != generation) {
                    self.held_keys.clear();
                    self.held_buttons.clear();
                }
                self.owner.observe(generation);
            }
            if event["owned"] == false
                || event["event"].as_str().is_some_and(|name| {
                    !name.starts_with("ime_")
                        && (name.contains("released") || name.contains("invalidated"))
                })
            {
                self.owner.revoke();
                self.held_keys.clear();
                self.held_buttons.clear();
            }
            if let Some(id) = event["id"].as_u64()
                && let Some((op, _)) = self.pending.remove(&id)
            {
                if event["ok"] == true {
                    match op.as_str() {
                        "attach" => {
                            self.attach_generation = event["result"]["generation"].as_u64();
                            ensure!(
                                self.attach_generation.is_some(),
                                "attach missing generation"
                            );
                        }
                        "claim" => {
                            let epoch = event["result"]["epoch"]
                                .as_u64()
                                .context("claim missing epoch")?;
                            if !self.owner.claim_reply(epoch) {
                                self.release("late claim")?;
                            }
                        }
                        _ => (),
                    }
                } else {
                    if op == "claim" {
                        self.owner.claim_failed();
                    }
                    if matches!(op.as_str(), "key" | "pointer" | "scroll" | "activate") {
                        self.release("native rejected input")?;
                    }
                    if matches!(op.as_str(), "attach" | "request_keyframe") {
                        bail!("{op} rejected: {}", event["error"]);
                    }
                    window.status(&format!("{op} rejected: {}", event["error"]))?;
                }
            }
        }
        if !self.client.events.is_empty() {
            (window.wake())();
        }
        if self.client.frames.has_changed().unwrap_or(false) {
            let frame = self.client.frames.borrow_and_update().clone();
            if let Some(frame) = frame {
                ensure!(
                    frame.meta["codec"] == "h264",
                    "video viewer requires H.264 metadata"
                );
                ensure!(
                    frame.meta["pid"].as_i64() == Some(self.pid)
                        && frame.meta["window_id"].as_u64() == Some(self.window_id),
                    "unexpected capture target"
                );
                // Control and media streams have independent ordering; defer the first
                // frame until Attach's generation is known rather than guessing.
                self.worker.offer(frame);
            }
        }
        if let Some(generation) = self.attach_generation {
            self.worker.allow_generation(generation);
        }
        if let Some(error) = self.worker.take_error() {
            bail!("decode worker: {error}");
        }
        if let Some(decoded) = self.worker.take_output() {
            if decoded.idr_chain_established {
                self.recovery.decoded_idr();
            }
            let times = self.presenter.present(&decoded.image)?;
            self.journal.record(json!({"event":"present_return","codec_generation":decoded.meta["codec_generation"],
                "codec_sequence":decoded.meta["codec_sequence"],"mapping_id":decoded.meta["mapping_id"],
                "meta":decoded.meta,"decode_start_ns":decoded.decode_start_ns,"decode_end_ns":decoded.decode_end_ns,
                "present_start_ns":times.present_start_ns,"present_end_ns":times.present_end_ns,
                "submit_start_ns":times.submit_start_ns,"submit_end_ns":times.submit_end_ns,
                "decode_started_us":decoded.decode_started_us,"decode_us":decoded.decode_us,
                "submit_us":times.submit_us,"present_return_us":times.present_us,
                "present_hr":times.hresult,"visible_time_known":false,"cpu_readback":false}))?;
            self.mapping = Some(decoded.meta);
        }
        if self.worker.needs_keyframe() {
            self.recovery.lost(Instant::now());
        }
        if self
            .recovery
            .request_due(Instant::now(), self.keyframe_pending())?
        {
            self.journal.record(
                json!({"event":"request_idr","completion":"awaiting successful IDR decode"}),
            )?;
            self.send(json!({"op":"request_keyframe"}))?;
        }
        window.status(if self.owner.epoch.is_some() {
            "CONTROL OWNED"
        } else {
            "VIEW ONLY"
        })?;
        Ok(())
    }
}
