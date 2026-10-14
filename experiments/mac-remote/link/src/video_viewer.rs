//! Independent H.264/D3D11 acceptance window. The JPEG/IME viewer remains separate.
use crate::{client::Client, identity::Identity, ownership::Ownership};
use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_graphics::{Device, DevicePolicy};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

mod connect;
mod decode;
mod journal;
mod recovery;
mod window;
use connect::Attempt;
use decode::DecodeWorker;
use journal::Journal;
use recovery::Recovery;
use window::{Event, Presenter, Window};

/// No window, capture, network connection, or input injection is created.
/// The optional first-frame readback is an acceptance measurement, not presentation.
pub fn decode_check(manifest: PathBuf, output_dir: PathBuf) -> Result<()> {
    decode::check(manifest, output_dir)
}

/// Attach capture only. F6 explicitly claims foreground-session input; F8 activates
/// the target only after that claim. F7/focus loss/close release input.
/// A zero duration retains connection errors in the window; F5 manually reconnects.
/// Request/recovery deadlines close that session, never silently reclaim input.
/// Positive durations bound unattended samples and fail on session errors.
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
    let result = run_logged(
        runtime,
        address,
        identity,
        pid,
        window_id,
        duration_seconds,
        &journal,
    );
    journal.finish_result(result)
}

fn run_logged(
    runtime: &tokio::runtime::Runtime,
    address: SocketAddr,
    identity: PathBuf,
    pid: i64,
    window_id: u64,
    duration_seconds: u64,
    journal: &Journal,
) -> Result<()> {
    let device = Device::new(DevicePolicy::Hardware)?;
    let window = Window::new(duration_seconds == 0)?;
    journal.set_wake(window.wake());
    // The window, device and swapchain survive a failed network session.
    let mut presenter = Presenter::new(device.clone(), window.hwnd(), [1, 1])?;
    journal.record(
        json!({"event":"viewer_started","pid":pid,"window_id":window_id,
        "duration_seconds":duration_seconds,"duration_mode":if duration_seconds==0 {"until_user_close"} else {"bounded_run"},
        "input_route":"session","ctrl_maps_to":"command",
        "manual_reconnect":duration_seconds==0,"window":window.diagnostics()?,
        "ime":false,"presentation":"D3D11 GPU copy to DXGI flip swapchain; no readback",
        "timing_scope":"local CPU decode/copy-submit/Present-return; not visible-screen latency"}),
    )?;
    let interactive = duration_seconds == 0;
    let deadline =
        (duration_seconds > 0).then(|| Instant::now() + Duration::from_secs(duration_seconds));
    let mut connecting: Option<Attempt<Client>> = None;
    let mut session: Option<Session> = None;
    let mut connect_requested = true;
    let mut attempt_id = 0u64;
    let mut received_frames = 0u64;
    let mut journal_failure: Option<String> = None;
    let result = (|| -> Result<()> {
        loop {
            let events = window.drain()?;
            if events.iter().any(|event| matches!(event, Event::Close)) {
                return Ok(());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                bounded_sample_complete(session.as_ref().map(|state| state.presented_frames))?;
                break;
            }
            if journal_failure.is_some() {
                // A failed evidence log cannot be repaired by a network
                // reconnect. Keep this error visible until the user closes.
                window.wait(
                    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
                )?;
                continue;
            }
            if interactive && events.iter().any(|event| matches!(event, Event::Reconnect)) {
                connect_requested = true;
            }

            let update = (|| -> Result<()> {
                journal.check()?;
                if connect_requested {
                    connect_requested = false;
                    // Cover the old image before tearing anything down. Inputs from
                    // this message batch belong to the old attempt and are discarded.
                    window.placeholder(
                        "Connecting to Mac…\nF5 restarts this attempt. Close cancels it.",
                        interactive,
                    )?;
                    window.status("CONNECTING — input released")?;
                    window.release_capture();
                    drop(connecting.take());
                    if let Some(mut old) = session.take() {
                        received_frames += old.shutdown("manual reconnect");
                    }
                    presenter.discard_image();
                    attempt_id += 1;
                    journal.record(json!({"event":"connection_started","attempt":attempt_id,"address":address.to_string()}))?;
                    let identity = identity.clone();
                    let wake = window.wake();
                    let connect_wake = wake.clone();
                    connecting = Some(Attempt::spawn(
                        runtime.handle(),
                        async move {
                            let identity = Identity::load(&identity)?;
                            Client::connect_video(address, &identity, connect_wake).await
                        },
                        wake,
                    ));
                } else if let Some(state) = &mut session {
                    for event in events {
                        state.input(event, &window, &mut presenter)?;
                    }
                }

                if let Some(result) = connecting.as_mut().and_then(Attempt::try_complete) {
                    // Taking the only receiver prevents a cancelled/older attempt
                    // from installing its result into this window later.
                    drop(connecting.take());
                    let client = result?;
                    let state = Session::new(
                        client,
                        device.clone(),
                        journal.clone(),
                        &window,
                        pid,
                        window_id,
                    )?;
                    session = Some(state);
                    journal.record(json!({"event":"connection_ready","attempt":attempt_id,"input_owned":false}))?;
                    window.placeholder("Connected — waiting for the first video frame.\nInput is released. F6 Claim / F8 Activate after the video appears.\nF5 reconnects.", interactive)?;
                }
                if let Some(state) = &mut session {
                    state.poll(&window, &mut presenter)?;
                    ensure!(!state.client.is_closed(), "QUIC link closed");
                    ensure!(
                        state
                            .pending_deadline()
                            .is_none_or(|deadline| Instant::now() < deadline),
                        "control reply deadline expired"
                    );
                }
                Ok(())
            })();

            if let Err(error) = update {
                connect_requested = false;
                let message = format!("{error:#}");
                // Revoke locally before any further input can be handled. The
                // closed native socket pair is authoritative for remote cleanup.
                window.placeholder(&format!("DISCONNECTED — input released\n\n{message}\n\nF5 or Reconnect tries again. No control is claimed automatically."), interactive)?;
                window.status("DISCONNECTED — F5 Reconnect — input released")?;
                window.release_capture();
                drop(connecting.take());
                if let Some(mut old) = session.take() {
                    received_frames += old.shutdown("connection failed");
                }
                presenter.discard_image();
                if let Err(log_error) = journal.record(json!({"event":"viewer_disconnected","attempt":attempt_id,"error":message,"window_retained":interactive,"window":window.diagnostics()?})) {
                    let message = format!("{log_error:#}");
                    window.placeholder(&format!("LOGGING FAILED — input and media stopped\n\n{message}\n\nClose and restart this test window. Reconnect is disabled."), false)?;
                    window.status("LOGGING FAILED — close and restart test window")?;
                    eprintln!("viewer journal failure; input and media stopped: {message}");
                    journal_failure = Some(message);
                }
                if !interactive {
                    return Err(error);
                }
            }

            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                bounded_sample_complete(session.as_ref().map(|state| state.presented_frames))?;
                break;
            }
            let pending_deadline = session.as_ref().and_then(Session::pending_deadline);
            let recovery_deadline = session
                .as_ref()
                .and_then(|state| state.recovery.next_deadline(state.keyframe_pending()));
            let next = [deadline, pending_deadline, recovery_deadline]
                .into_iter()
                .flatten()
                .min();
            window.wait(next.map(|deadline| deadline.saturating_duration_since(now)))?;
        }
        Ok(())
    })();
    drop(connecting.take());
    window.release_capture();
    if let Some(mut old) = session.take() {
        received_frames += old.shutdown("viewer exit");
    }
    let stopped = journal.record(
        json!({"event":"viewer_stopped","error":result.as_ref().err().map(|e|format!("{e:#}")),
        "attempts":attempt_id,"received_frames":received_frames}),
    );
    if let Some(error) = journal_failure {
        return Err(anyhow::anyhow!("viewer journal failure: {error}"));
    }
    result.and(stopped)
}

/// Connection/receipt/decode alone does not complete a bounded video sample.
/// Only an actual S_OK Present counts; this still makes no physical-visible-time claim.
fn bounded_sample_complete(presented_frames: Option<u64>) -> Result<()> {
    ensure!(
        presented_frames.is_some_and(|frames| frames > 0),
        "bounded video sample deadline reached before any frame was presented ({})",
        if presented_frames.is_some() {
            "connected but no successful Present"
        } else {
            "connection still pending"
        }
    );
    Ok(())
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
    worker: DecodeWorker,
    recovery: Recovery,
    presented_frames: u64,
}

impl Session {
    fn new(
        client: Client,
        device: Arc<Device>,
        journal: Journal,
        window: &Window,
        pid: i64,
        window_id: u64,
    ) -> Result<Self> {
        let worker = DecodeWorker::new(
            device,
            journal.clone(),
            window.wake(),
            client
                .video_queue
                .clone()
                .context("video delivery queue missing")?,
            pid,
            window_id,
        )?;
        let mut state = Self {
            client,
            journal,
            owner: Ownership::default(),
            pending: HashMap::new(),
            next_id: 1,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            mapping: None,
            attach_generation: None,
            worker,
            recovery: Recovery::awaiting_first_frame(Instant::now()),
            presented_frames: 0,
        };
        state.send(
            json!({"op":"attach","pid":pid,"window_id":window_id,"mode":"window","codec":"h264"}),
        )?;
        state.send(json!({"op":"status"}))?;
        // Three immediate RTT/clock-bound samples per connection; no polling timer.
        for _ in 0..3 {
            state.send(json!({"op":"ping"}))?;
        }
        Ok(state)
    }
    fn shutdown(&mut self, reason: &str) -> u64 {
        let _ = self.release(reason);
        self.owner = Ownership::default();
        self.pending.clear();
        self.mapping = None;
        self.attach_generation = None;
        self.client.close();
        self.worker.stop();
        self.client.received_frame_count()
    }
    fn pending_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|(_, sent)| *sent + Duration::from_secs(10))
            .min()
    }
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
    fn input(&mut self, event: Event, window: &Window, presenter: &mut Presenter) -> Result<()> {
        match event {
            Event::Redraw => {
                if let Some(times) = presenter.redraw()? {
                    if times.hresult == 0 {
                        self.presented_frames += 1;
                    }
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
    fn poll(&mut self, window: &Window, presenter: &mut Presenter) -> Result<()> {
        for _ in 0..128 {
            let Ok(event) = self.client.events.try_recv() else {
                break;
            };
            self.journal
                .record(json!({"event":"control","message":event}))?;
            if event["event"] == "link_closed" {
                bail!(
                    "QUIC link closed: {}",
                    event["reason"].as_str().unwrap_or("unknown reason")
                );
            }
            if event["event"] == "media_loss" && self.worker.media_loss(&event) {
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
        // QUIC feeds the bounded decode queue directly. The UI only authorizes
        // Attach's generation and consumes fully decoded latest output.
        if let Some(generation) = self.attach_generation {
            self.worker.allow_generation(generation);
        }
        if let Some(notice) = self.worker.take_notice() {
            self.journal.record(notice)?;
        }
        if let Some(error) = self.worker.take_error() {
            bail!("decode worker: {error}");
        }
        if let Some(decoded) = self.worker.take_output() {
            if decoded.idr_chain_established {
                self.recovery.decoded_idr();
            }
            let times = presenter.present(&decoded.image)?;
            if times.hresult == 0 {
                self.presented_frames += 1;
            }
            window.show_video()?;
            self.journal.record(json!({"event":"present_return","codec_generation":decoded.meta["codec_generation"],"is_keyframe":decoded.meta["is_keyframe"],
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

#[cfg(test)]
mod tests {
    use super::bounded_sample_complete;

    #[test]
    fn bounded_sample_pending_connect_cannot_report_success() {
        let error = bounded_sample_complete(None).unwrap_err().to_string();
        assert!(error.contains("before any frame was presented"));
        assert!(error.contains("connection still pending"));
    }

    #[test]
    fn bounded_sample_connected_without_present_cannot_report_success() {
        let error = bounded_sample_complete(Some(0)).unwrap_err().to_string();
        assert!(error.contains("before any frame was presented"));
        assert!(error.contains("connected but no successful Present"));
    }

    #[test]
    fn bounded_sample_with_successful_present_can_finish() {
        bounded_sample_complete(Some(1)).unwrap();
    }
}
