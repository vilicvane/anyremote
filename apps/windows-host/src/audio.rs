//! Explicit APP process-tree capture, outside the native input actor. A retired
//! stream keeps its original thread until native capture has actually dropped.
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    RequestId,
    audio::{AudioPacket, AudioProfile},
};
use anyremote_windows_audio::{Cancellation, Capture, Processing, Source};
use anyremote_windows_control::TrackedWindow;
use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU32,
    ops::ControlFlow,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
};

pub(crate) mod native;
const MAX_CAPTURES: usize = anyremote_session::MAX_MAPPED_WINDOWS + 16;

/// Authorized native capture source for an audio slot.
#[derive(Clone)]
pub(crate) enum AudioTarget {
    Window(TrackedWindow),
    TrayProcess { icon_id: String, pid: u32 },
    Desktop,
    Session,
}

#[derive(Debug)]
pub(crate) struct AudioBusy(&'static str);

impl std::fmt::Display for AudioBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for AudioBusy {}
const QUEUED_PACKETS: usize = 24;
pub(crate) const PACKET_AGE: Duration = Duration::from_millis(300);
/// Trailing silence kept after sound stops (200 ms at 48 kHz) so the remote
/// speaker ring drains cleanly to zero without clicks before pausing packet
/// transmission during prolonged app silence.
const SILENCE_HANGOVER_FRAMES: u32 = 9_600;
/// Peak sample magnitude (`i16`) treated as silence (~-78 dBFS).
/// Windows WASAPI `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` injects ±1 LSB TPDF
/// dither into silent Process Loopback buffers (`AUDCLNT_BUFFERFLAGS_SILENT`
/// cleared), which would otherwise bypass an exact all-zero check and flood
/// QUIC with idle audio packets.
const SILENCE_PEAK_THRESHOLD: u16 = 4;

fn pcm_is_silent(pcm: &[u8]) -> bool {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .all(|&chunk| i16::from_le_bytes(chunk).unsigned_abs() <= SILENCE_PEAK_THRESHOLD)
}

#[derive(Debug)]
struct SilenceGate {
    hangover_remaining: u32,
    suppressed: bool,
}

impl Default for SilenceGate {
    fn default() -> Self {
        Self {
            hangover_remaining: 0,
            suppressed: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GateDecision {
    resumed: bool,
    force_silent: bool,
}

impl SilenceGate {
    /// Returns `Some(decision)` when `packet` should be encoded and transmitted
    /// (`resumed == true` marks a discontinuity after suppressed silence;
    /// `force_silent == true` marks hangover packets whose PCM should be zeroed
    /// with `silent: true` even when `AUTOCONVERTPCM` injects ±1 LSB dither),
    /// or `None` when the app is silent beyond the hangover tail.
    fn admit(&mut self, packet: &anyremote_windows_audio::Packet) -> Option<GateDecision> {
        let is_silent = packet.silent || pcm_is_silent(&packet.pcm);
        if !is_silent {
            let resumed = self.suppressed;
            self.suppressed = false;
            self.hangover_remaining = SILENCE_HANGOVER_FRAMES;
            return Some(GateDecision {
                resumed,
                force_silent: false,
            });
        }
        if self.hangover_remaining > 0 {
            self.hangover_remaining = self.hangover_remaining.saturating_sub(packet.frames.max(1));
            return Some(GateDecision {
                resumed: false,
                force_silent: true,
            });
        }
        self.suppressed = true;
        None
    }
}

/// Direct delivery handle for an admitted audio slot: transmits `Opus10`
/// datagrams straight from the MMCSS `"Pro Audio"` capture thread (bypassing
/// Tokio `mpsc` and connection `select!` contention) and falls back to the
/// async uni-stream channel for `Pcm` or non-datagram peers.
#[derive(Clone)]
pub(crate) struct DirectAudioTx {
    datagram: Option<(
        anyremote_session::AudioSender,
        Arc<crate::network::HostNetTelemetry>,
    )>,
    fallback: tokio::sync::mpsc::Sender<Delivery>,
}

impl DirectAudioTx {
    pub(crate) fn new(
        datagram: Option<(
            anyremote_session::AudioSender,
            Arc<crate::network::HostNetTelemetry>,
        )>,
        fallback: tokio::sync::mpsc::Sender<Delivery>,
    ) -> Self {
        Self { datagram, fallback }
    }

    #[cfg(test)]
    pub(crate) fn from_channel(fallback: tokio::sync::mpsc::Sender<Delivery>) -> Self {
        Self {
            datagram: None,
            fallback,
        }
    }

    pub(crate) fn try_send(&self, mut delivery: Delivery) -> Result<(), ()> {
        if Instant::now() >= delivery.expires || !*delivery.allowed.borrow_and_update() {
            if let Some((_, telemetry)) = &self.datagram {
                telemetry.on_audio_drop();
            }
            return Err(());
        }
        if let Some((sender, telemetry)) = &self.datagram {
            match sender.try_send_datagram(&delivery.frame) {
                Ok(true) => {
                    telemetry.on_audio_datagram();
                    return Ok(());
                }
                Ok(false) => {}
                Err(_) => {
                    telemetry.on_audio_drop();
                    return Err(());
                }
            }
        }
        self.fallback.try_send(delivery).map_err(|_| ())
    }
}

/// The network must race every in-flight stream against this permanent grant
/// revocation; checking only while dequeuing leaves bytes writable after Stop.
pub(crate) struct Delivery {
    pub frame: AudioPacket,
    pub expires: Instant,
    pub allowed: tokio::sync::watch::Receiver<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub connection: u64,
    pub attachment: u64,
    pub generation: u64,
    pub profile: AudioProfile,
}

pub(crate) struct Stamped {
    pub at: Instant,
    pub frame: AudioPacket,
}

#[derive(Default)]
struct Mailbox {
    started: bool,
    frames: VecDeque<Stamped>,
    gap: bool,
}

impl Mailbox {
    fn push(&mut self, mut frame: AudioPacket, now: Instant) {
        while self
            .frames
            .front()
            .is_some_and(|p| now.duration_since(p.at) >= PACKET_AGE)
            || self.frames.len() >= QUEUED_PACKETS
        {
            self.frames.pop_front();
            self.gap = true;
        }
        if self.gap {
            if let Some(first) = self.frames.front_mut() {
                first.frame.mark_discontinuity();
            } else {
                frame.mark_discontinuity();
            }
            self.gap = false;
        }
        self.frames.push_back(Stamped { at: now, frame });
    }
}

struct Slot {
    scope: Scope,
    target: AudioTarget,
    start_request: Option<RequestId>,
    stop_request: Option<RequestId>,
    admitted: Arc<AtomicBool>,
    direct_sender: Option<DirectAudioTx>,
    cancelled: Arc<AtomicBool>,
    cancellation: Cancellation,
    grant: tokio::sync::watch::Sender<bool>,
    mailbox: Arc<Mutex<Mailbox>>,
    thread: JoinHandle<Result<()>>,
}

pub(crate) enum Notice {
    Started {
        scope: Scope,
        request: RequestId,
    },
    Frame {
        scope: Scope,
        delivery: Delivery,
    },
    Stopped {
        scope: Scope,
        start_request: Option<RequestId>,
        stop_request: Option<RequestId>,
        result: Result<()>,
    },
}

pub(crate) struct Audio {
    slots: HashMap<u64, Slot>,
    next: u64,
    wake: Arc<OwnedHandle>,
    #[cfg(test)]
    test_starts: Option<std::sync::mpsc::SyncSender<tests::TestCapture>>,
}

impl Audio {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: new auto-reset event, owned by the manager and its workers.
        let raw = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: ownership of the newly allocated event transfers exactly once.
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw.0) });
        Ok(Self {
            slots: HashMap::new(),
            next: 1,
            wake,
            #[cfg(test)]
            test_starts: None,
        })
    }

    pub(crate) fn wait_handles(&self) -> Vec<HANDLE> {
        // Thread handles close the final-notification/actual-exit race. A worker
        // may signal its mailbox before returning, but only thread exit retires it.
        std::iter::once(HANDLE(self.wake.as_raw_handle()))
            .chain(
                self.slots
                    .values()
                    .map(|slot| HANDLE(slot.thread.as_raw_handle())),
            )
            .collect()
    }

    pub(crate) fn check_start(&self, connection: u64, attachment: u64) -> Result<()> {
        if self.slots.len() >= MAX_CAPTURES {
            return Err(AudioBusy("APP audio capture limit reached").into());
        }
        if self
            .slots
            .values()
            .any(|s| s.scope.connection == connection && s.scope.attachment == attachment)
        {
            return Err(AudioBusy("previous APP audio for this attachment has not stopped").into());
        }
        Ok(())
    }

    pub(crate) fn start(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        target: TrackedWindow,
        profile: AudioProfile,
        direct_sender: Option<DirectAudioTx>,
    ) -> Result<u64> {
        self.check_start(connection, attachment)?;
        target.validate()?;
        self.start_target(
            connection,
            request,
            attachment,
            AudioTarget::Window(target),
            profile,
            direct_sender,
        )
    }

    pub(crate) fn start_desktop(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        profile: AudioProfile,
        direct_sender: Option<DirectAudioTx>,
    ) -> Result<u64> {
        self.check_start(connection, attachment)?;
        self.start_target(
            connection,
            request,
            attachment,
            AudioTarget::Desktop,
            profile,
            direct_sender,
        )
    }

    pub(crate) fn start_session(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        profile: AudioProfile,
        direct_sender: Option<DirectAudioTx>,
    ) -> Result<u64> {
        self.check_start(connection, attachment)?;
        self.start_target(
            connection,
            request,
            attachment,
            AudioTarget::Session,
            profile,
            direct_sender,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_tray_process(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        icon_id: String,
        pid: u32,
        profile: AudioProfile,
        direct_sender: Option<DirectAudioTx>,
    ) -> Result<u64> {
        self.check_start(connection, attachment)?;
        ensure!(pid != 0, "tray audio process ID must be nonzero");
        if self.slots.values().any(|s| {
            s.scope.connection == connection
                && matches!(&s.target, AudioTarget::TrayProcess { icon_id: existing, .. } if existing == &icon_id)
        }) {
            return Err(AudioBusy("tray audio is already active for this icon").into());
        }
        self.start_target(
            connection,
            request,
            attachment,
            AudioTarget::TrayProcess { icon_id, pid },
            profile,
            direct_sender,
        )
    }

    fn start_target(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        target: AudioTarget,
        profile: AudioProfile,
        direct_sender: Option<DirectAudioTx>,
    ) -> Result<u64> {
        let generation = self.next;
        self.next = self
            .next
            .checked_add(1)
            .context("audio generation exhausted")?;
        let scope = Scope {
            connection,
            attachment,
            generation,
            profile,
        };
        let admitted = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Cancellation::new()?;
        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let (grant, _) = tokio::sync::watch::channel(true);
        let worker_target = target.clone();
        let worker_admitted = admitted.clone();
        let worker_cancelled = cancelled.clone();
        let worker_cancellation = cancellation.clone();
        let worker_mailbox = mailbox.clone();
        let wake = self.wake.clone();
        let worker_grant = grant.clone();
        #[cfg(test)]
        let direct_sender = if self.test_starts.is_some() {
            None
        } else {
            direct_sender
        };
        let worker_direct_sender = direct_sender.clone();
        let spawn_native = move || {
            std::thread::Builder::new()
                .name("app-audio".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        capture(
                            scope,
                            &worker_target,
                            &worker_admitted,
                            &worker_cancelled,
                            &worker_cancellation,
                            &worker_grant,
                            &worker_mailbox,
                            &wake,
                            worker_direct_sender.as_ref(),
                        )
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("APP audio capture thread panicked")));
                    worker_grant.send_replace(false);
                    result
                })
        };
        #[cfg(not(test))]
        let thread = spawn_native()?;
        #[cfg(test)]
        let thread = if let Some(starts) = &self.test_starts
            && let AudioTarget::Window(window_target) = &target
        {
            tests::Spawn {
                scope,
                request,
                target: window_target.clone(),
                cancelled: cancelled.clone(),
                mailbox: mailbox.clone(),
                grant: grant.clone(),
                wake: self.wake.clone(),
            }
            .start(starts)?
        } else {
            spawn_native()?
        };
        self.slots.insert(
            generation,
            Slot {
                scope,
                target,
                start_request: Some(request),
                stop_request: None,
                admitted,
                direct_sender,
                cancelled,
                cancellation,
                grant,
                mailbox,
                thread,
            },
        );
        Ok(generation)
    }

    pub(crate) fn stop(
        &mut self,
        connection: u64,
        request: RequestId,
        attachment: u64,
        generation: u64,
    ) -> Result<()> {
        let slot = self
            .slots
            .get_mut(&generation)
            .context("audio generation is retired")?;
        ensure!(
            slot.scope.connection == connection && slot.scope.attachment == attachment,
            "audio belongs to another attachment"
        );
        ensure!(slot.stop_request.is_none(), "audio stop is already pending");
        slot.stop_request = Some(request);
        Self::cancel(slot);
        Ok(())
    }

    fn cancel(slot: &Slot) {
        slot.grant.send_replace(false);
        slot.cancelled.store(true, Ordering::Release);
        let _ = slot.cancellation.cancel();
        if let Ok(mut mailbox) = slot.mailbox.lock() {
            mailbox.frames.clear();
        }
    }

    pub(crate) fn cancel_matching(&self, connection: Option<u64>, attachment: Option<u64>) {
        for slot in self.slots.values().filter(|s| {
            connection.is_none_or(|c| s.scope.connection == c)
                && attachment.is_none_or(|a| s.scope.attachment == a)
        }) {
            Self::cancel(slot);
        }
    }

    /// No permission is derived here. The actor checks its current catalog and
    /// session grant; this independently checks the retained native lifetime.
    pub(crate) fn scopes(&self) -> Vec<(Scope, AudioTarget)> {
        self.slots
            .values()
            .map(|s| (s.scope, s.target.clone()))
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Flush pre-admission buffered frames in strict FIFO order and hand off
    /// subsequent live delivery directly to the capture thread. Called by
    /// `Runtime` strictly AFTER `ServerEvent::AppAudioStarted` is enqueued on
    /// the control outbox so audio frames never race ahead of route admission.
    pub(crate) fn admit_direct(&mut self, generation: u64) {
        let Some(slot) = self.slots.get_mut(&generation) else {
            return;
        };
        let Some(tx) = &slot.direct_sender else {
            return;
        };
        let stopped = slot.cancelled.load(Ordering::Acquire) || !*slot.grant.borrow();
        if stopped || slot.start_request.is_some() {
            return;
        }
        if let Ok(mut mailbox) = slot.mailbox.lock() {
            let now = Instant::now();
            let mut gap = false;
            for packet in mailbox.frames.drain(..) {
                if now.duration_since(packet.at) >= PACKET_AGE {
                    gap = true;
                    continue;
                }
                let mut frame = packet.frame;
                if gap {
                    frame.mark_discontinuity();
                    gap = false;
                }
                if tx
                    .try_send(Delivery {
                        frame,
                        expires: packet.at + PACKET_AGE,
                        allowed: slot.grant.subscribe(),
                    })
                    .is_err()
                {
                    gap = true;
                }
            }
            // Release pairs with capture thread's Acquire load: once true,
            // every pre-admission frame has already been flushed in FIFO order
            // under `mailbox.lock()` and no further frames enter `mailbox`.
            slot.admitted.store(true, Ordering::Release);
        }
    }

    pub(crate) fn drain(&mut self) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut ended = Vec::new();
        for (&id, slot) in &mut self.slots {
            let stopped = slot.cancelled.load(Ordering::Acquire) || !*slot.grant.borrow();
            if let Ok(mut mailbox) = slot.mailbox.lock() {
                if mailbox.started
                    && !stopped
                    && let Some(request) = slot.start_request.take()
                {
                    notices.push(Notice::Started {
                        scope: slot.scope,
                        request,
                    });
                }
                if slot.direct_sender.is_none() {
                    let now = Instant::now();
                    for packet in mailbox.frames.drain(..) {
                        if !stopped
                            && slot.start_request.is_none()
                            && now.duration_since(packet.at) < PACKET_AGE
                        {
                            notices.push(Notice::Frame {
                                scope: slot.scope,
                                delivery: Delivery {
                                    frame: packet.frame,
                                    expires: packet.at + PACKET_AGE,
                                    allowed: slot.grant.subscribe(),
                                },
                            });
                        }
                    }
                }
            }
            if slot.thread.is_finished() {
                ended.push(id);
            }
        }
        for id in ended {
            let slot = self
                .slots
                .remove(&id)
                .expect("finished audio slot retained");
            let result = slot
                .thread
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("APP audio capture thread panicked")));
            notices.push(Notice::Stopped {
                scope: slot.scope,
                start_request: slot.start_request,
                stop_request: slot.stop_request,
                result,
            });
        }
        notices
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // Last resort cancellation; normal runtime shutdown drains original
        // thread handles. Drop does not announce stopped or join a native call.
        self.cancel_matching(None, None);
    }
}

fn wake(event: &OwnedHandle) {
    // SAFETY: caller retains the event; signaling never dispatches native input.
    let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
}

#[allow(clippy::too_many_arguments)]
fn capture(
    scope: Scope,
    target: &AudioTarget,
    admitted: &AtomicBool,
    cancelled: &AtomicBool,
    cancellation: &Cancellation,
    grant: &tokio::sync::watch::Sender<bool>,
    mailbox: &Mutex<Mailbox>,
    event: &OwnedHandle,
    direct_sender: Option<&DirectAudioTx>,
) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    let (process, source) = match target {
        AudioTarget::Window(win) => {
            let pid = native::process_id(win)?;
            let process = crate::native::ProcessLease::open(pid)?;
            native::same_logon(process.handle())?;
            win.validate()?;
            ensure!(process.alive(), "APP audio process exited before capture");
            (
                Some(process),
                Source::ProcessTree(NonZeroU32::new(pid).context("zero APP process")?),
            )
        }
        AudioTarget::TrayProcess { pid, .. } => {
            let process = crate::native::ProcessLease::open(*pid)?;
            native::same_logon(process.handle())?;
            ensure!(process.alive(), "tray audio process exited before capture");
            (
                Some(process),
                Source::ProcessTree(NonZeroU32::new(*pid).context("zero tray process")?),
            )
        }
        AudioTarget::Desktop | AudioTarget::Session => (None, Source::SessionLoopback),
    };
    if cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut capture = Capture::open(source.clone(), Processing::System)?;
    if let AudioTarget::Window(win) = target {
        win.validate()?;
    }
    if let Some(process) = &process {
        ensure!(
            process.alive(),
            "APP audio process exited during activation"
        );
    }
    if cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut encoder = anyremote_windows_audio_render::AppEncoder::new(
        scope.attachment,
        scope.generation,
        scope.profile,
    )?;
    mailbox
        .lock()
        .map_err(|_| anyhow::anyhow!("audio mailbox poisoned"))?
        .started = true;
    wake(event);
    let mut packet_error = None;
    let mut silence_gate = SilenceGate::default();
    let mut direct_gap = false;
    let mut discontinuity_count = 0u64;
    let mut last_discontinuity_log: Option<Instant> = None;
    let mut cap_stall_count = 0u64;
    let mut last_cap_stall_log: Option<Instant> = None;
    let mut last_active_capture: Option<(Instant, u64, u32)> = None;
    let reason = loop {
        let run_result = capture.run_reusing(cancellation, |packet| {
            let produced = Instant::now();
            if cancelled.load(Ordering::Acquire) {
                return ControlFlow::Break(());
            }
            let result = (|| -> Result<()> {
                match target {
                    AudioTarget::Window(win) => win.validate()?,
                    AudioTarget::TrayProcess { .. } => {
                        if let Some(process) = &process {
                            ensure!(process.alive(), "tray audio process exited");
                        }
                    }
                    AudioTarget::Desktop | AudioTarget::Session => {}
                }
                let Some(decision) = silence_gate.admit(packet) else {
                    last_active_capture = None;
                    return Ok(());
                };
                if decision.force_silent {
                    last_active_capture = None;
                } else {
                    if !decision.resumed
                        && !packet.discontinuity
                        && let Some((prev_at, prev_qpc, prev_frames)) = last_active_capture
                    {
                        let dt_ms = produced.saturating_duration_since(prev_at).as_millis() as u32;
                        let qpc_err_ms = if packet.timestamp_valid && prev_qpc != 0 {
                            let dq_ms =
                                packet.qpc_100ns.saturating_sub(prev_qpc) as f64 / 10_000.0;
                            let exp_ms = f64::from(prev_frames) / 48.0;
                            (dq_ms - exp_ms).abs()
                        } else {
                            0.0
                        };
                        if dt_ms > 35 || qpc_err_ms > 5.0 {
                            cap_stall_count = cap_stall_count.saturating_add(1);
                            if last_cap_stall_log.is_none_or(|t| {
                                produced.saturating_duration_since(t) >= Duration::from_secs(5)
                            }) {
                                last_cap_stall_log = Some(produced);
                                crate::diagnostic!(
                                    "host_audio_capture_anomaly attachment={} generation={} count={} dt_ms={} qpc_err_ms={:.1} prev_frames={} frames={}",
                                    scope.attachment,
                                    scope.generation,
                                    cap_stall_count,
                                    dt_ms,
                                    qpc_err_ms,
                                    prev_frames,
                                    packet.frames,
                                );
                            }
                        }
                    }
                    last_active_capture = Some((
                        produced,
                        if packet.timestamp_valid {
                            packet.qpc_100ns
                        } else {
                            0
                        },
                        packet.frames,
                    ));
                }
                if packet.discontinuity && !decision.resumed {
                    discontinuity_count = discontinuity_count.saturating_add(1);
                    if last_discontinuity_log
                        .is_none_or(|t| produced.saturating_duration_since(t) >= Duration::from_secs(5))
                    {
                        last_discontinuity_log = Some(produced);
                        crate::diagnostic!(
                            "host_audio_discontinuity attachment={} generation={} count={} frames={} pos={}",
                            scope.attachment,
                            scope.generation,
                            discontinuity_count,
                            packet.frames,
                            packet.device_position,
                        );
                    }
                }
                let frames = if decision.force_silent && !packet.silent {
                    let silent_packet = anyremote_windows_audio::Packet {
                        pcm: vec![0u8; packet.pcm.len()],
                        frames: packet.frames,
                        device_position: packet.device_position,
                        qpc_100ns: packet.qpc_100ns,
                        timestamp_valid: packet.timestamp_valid,
                        discontinuity: packet.discontinuity,
                        silent: true,
                    };
                    encoder.encode(&silent_packet, produced)?
                } else if decision.resumed && !packet.discontinuity {
                    let resumed_packet = anyremote_windows_audio::Packet {
                        pcm: packet.pcm.clone(),
                        frames: packet.frames,
                        device_position: packet.device_position,
                        qpc_100ns: packet.qpc_100ns,
                        timestamp_valid: packet.timestamp_valid,
                        discontinuity: true,
                        silent: packet.silent,
                    };
                    encoder.encode(&resumed_packet, produced)?
                } else {
                    encoder.encode(packet, produced)?
                };
                if frames.is_empty() {
                    return Ok(());
                }
                if let Some(tx) = direct_sender {
                    let mut send_direct = admitted.load(Ordering::Acquire);
                    if !send_direct {
                        let mut mb = mailbox
                            .lock()
                            .map_err(|_| anyhow::anyhow!("audio mailbox poisoned"))?;
                        if admitted.load(Ordering::Acquire) {
                            // `admit_direct` flushed all prior frames under this
                            // lock before releasing `admitted = true`.
                            send_direct = true;
                        } else {
                            if !cancelled.load(Ordering::Acquire) {
                                for (captured, frame) in frames {
                                    mb.push(frame, captured);
                                }
                            }
                            drop(mb);
                            wake(event);
                            return Ok(());
                        }
                    }
                    if send_direct {
                        // Lock-free hot path: bypass the Runtime actor thread so
                        // catalog observation spikes never delay live audio delivery.
                        let now = Instant::now();
                        for (at, mut frame) in frames {
                            if cancelled.load(Ordering::Acquire) || !*grant.borrow() {
                                break;
                            }
                            if now.duration_since(at) >= PACKET_AGE {
                                direct_gap = true;
                                continue;
                            }
                            if direct_gap {
                                frame.mark_discontinuity();
                                direct_gap = false;
                            }
                            let delivery = Delivery {
                                frame,
                                expires: at + PACKET_AGE,
                                allowed: grant.subscribe(),
                            };
                            if tx.try_send(delivery).is_err() {
                                direct_gap = true;
                            }
                        }
                        return Ok(());
                    }
                }
                let mut mailbox = mailbox
                    .lock()
                    .map_err(|_| anyhow::anyhow!("audio mailbox poisoned"))?;
                if !cancelled.load(Ordering::Acquire) {
                    for (captured, frame) in frames {
                        mailbox.push(frame, captured);
                    }
                }
                drop(mailbox);
                wake(event);
                Ok(())
            })();
            if let Err(error) = result {
                packet_error = Some(error);
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        // Capture::run returning alone does not stop WASAPI. Drop it explicitly
        // before reopening or returning.
        drop(capture);
        let reason = run_result?;
        if matches!(reason, anyremote_windows_audio::StopReason::DeviceChanged)
            && matches!(target, AudioTarget::Desktop | AudioTarget::Session)
            && !cancelled.load(Ordering::Acquire)
            && packet_error.is_none()
        {
            crate::diagnostic!(
                "Session audio default render device changed; reopening loopback: attachment={} generation={}",
                scope.attachment,
                scope.generation,
            );
            capture = Capture::open(source.clone(), Processing::System)?;
            direct_gap = true;
            last_active_capture = None;
            continue;
        }
        break reason;
    };
    crate::diagnostic!(
        "APP audio capture ended: attachment={} generation={} reason={reason:?}",
        scope.attachment,
        scope.generation,
    );
    if let Some(error) = packet_error {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::TestCapture;
