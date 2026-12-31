use crate::{
    adaptive::{AdaptivePacer, FRAMES_PER_MS, MIN_TARGET_MS},
    queue::{CAPACITY_FRAMES, FRAME_BYTES, Queue},
};
use anyhow::{Context, Result, ensure};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::*,
        System::{Com::*, Threading::*},
    },
    core::{Interface, PCWSTR},
};

/// 240 ms shared-mode WASAPI render buffer (in 100 ns units).
const RENDER_BUFFER_100NS: i64 = 2_400_000;
/// Hold 80 ms inside WASAPI's hardware ring (leaving 70 ms after each 10 ms
/// quantum, immune to 35–65 ms client GPU/DPC scheduling spikes) while keeping
/// the remaining adaptive jitter cushion inside `Queue`.
const TARGET_PADDING_FRAMES: u32 = FRAMES_PER_MS * 80;
/// Silent wake-up prime written when the first cold-start packet arrives so
/// Bluetooth / USB-C / DSP render hardware wakes in parallel with prebuffering.
const WAKE_PRIME_FRAMES: u32 = FRAMES_PER_MS * 10;
/// Keep WASAPI warm across track switches, seeks, pauses, and notifications so
/// Bluetooth / DSP endpoints do not constantly suspend and add 0.2-2 s wake
/// latency; stop only after 15 s of sustained silence for battery/sleep.
const IDLE_STOP_DELAY: Duration = Duration::from_secs(15);

/// Typed error returned by [`Playback::run`] when the selected render endpoint
/// changed (e.g. default speaker/headset switch), allowing callers to reopen
/// local WASAPI output in-place without tearing down remote host capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderEndpointChanged;

impl std::fmt::Display for RenderEndpointChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("render endpoint changed")
    }
}

impl std::error::Error for RenderEndpointChanged {}

/// Lock-free runtime playback telemetry for client diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackStats {
    /// Total stereo PCM frames written to the WASAPI render ring.
    pub rendered_frames: u64,
    /// Active-audio underruns observed while playback was running.
    pub underruns: u64,
    /// Current adaptive jitter-buffer target depth in milliseconds.
    pub target_ms: u32,
    /// Most recent observed total buffered depth (WASAPI padding + queue) in ms.
    pub buffered_ms: u32,
    /// Cumulative stereo frames inserted by silence-pad or smooth micro-resampling.
    pub expand_frames: u64,
    /// Cumulative stereo frames removed by silence-drop or smooth micro-resampling.
    pub compress_frames: u64,
}

mod watch;

/// Explicit sink. Virtual microphone ingress must supply its locally configured
/// endpoint identity. Opening it can never select the physical speaker.
pub enum Endpoint {
    /// Default multimedia render device, with the user's system processing.
    DefaultSpeaker,
    /// Specific render endpoint, preferring raw PCM for a virtual microphone.
    Explicit(String),
}

pub(super) struct Event(OwnedHandle);
impl Event {
    pub(super) fn new(manual: bool) -> Result<Self> {
        // SAFETY: CreateEventW returns a new owned unnamed event.
        let handle = unsafe { CreateEventW(None, manual, false, None)? };
        // SAFETY: transfer its sole ownership to OwnedHandle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }
    pub(super) fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
    pub(super) fn signal(&self) -> Result<()> {
        // SAFETY: the owned event is live for this call.
        unsafe { SetEvent(self.handle())? };
        Ok(())
    }
}

/// A bounded single-generation PCM sink. Constructing and feeding it does
/// not open any device. Call `run` once on a dedicated worker thread.
pub struct Playback {
    queue: Mutex<Queue>,
    changed: Event,
    cancelled: Event,
    stopped: AtomicBool,
    claimed: AtomicBool,
    rendered: AtomicU64,
    underruns: AtomicU64,
    expand_frames: AtomicU64,
    compress_frames: AtomicU64,
    target_ms: AtomicU32,
    buffered_ms: AtomicU32,
    arrival_gap_ms: AtomicU32,
    max_arrival_gap_ms: AtomicU32,
    min_padding_ms: AtomicU32,
    max_render_wake_ms: AtomicU32,
    last_push: Mutex<Option<Instant>>,
    open_info: Mutex<Option<String>>,
}

impl Playback {
    /// Create a fresh, empty generation.
    pub fn new() -> Result<Self> {
        Ok(Self {
            queue: Default::default(),
            changed: Event::new(false)?,
            cancelled: Event::new(true)?,
            stopped: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
            rendered: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            expand_frames: AtomicU64::new(0),
            compress_frames: AtomicU64::new(0),
            target_ms: AtomicU32::new(MIN_TARGET_MS),
            buffered_ms: AtomicU32::new(0),
            arrival_gap_ms: AtomicU32::new(0),
            max_arrival_gap_ms: AtomicU32::new(0),
            min_padding_ms: AtomicU32::new(u32::MAX),
            max_render_wake_ms: AtomicU32::new(0),
            last_push: Mutex::new(None),
            open_info: Mutex::new(None),
        })
    }
    /// Queue whole stereo frames. After stop, packets are rejected; allocate a
    /// new sink for any subsequent attachment or generation.
    pub fn push(&self, pcm: &[u8]) -> Result<()> {
        self.push_with_discontinuity(pcm, false)
    }

    /// Queue whole stereo frames while tagging whether this packet starts a
    /// fresh segment after deliberate host silence/discontinuity so genuine
    /// network stalls (including >= 300 ms Wi-Fi stalls) are measured cleanly
    /// without mistaking deliberate app pauses for network jitter.
    pub fn push_with_discontinuity(&self, pcm: &[u8], discontinuity: bool) -> Result<()> {
        let now = Instant::now();
        {
            let mut last = self.last_push.lock().unwrap();
            if !discontinuity && let Some(prev) = *last {
                let gap = now.saturating_duration_since(prev).as_millis() as u32;
                self.max_arrival_gap_ms
                    .fetch_max(gap.min(9_999), Ordering::Relaxed);
                if (65..=1_000).contains(&gap) {
                    self.arrival_gap_ms.fetch_max(gap, Ordering::Relaxed);
                }
            }
            *last = Some(now);
        }
        let mut queue = self.queue.lock().unwrap();
        ensure!(
            !self.stopped.load(Ordering::Acquire),
            "playback generation stopped"
        );
        queue.push(pcm)?;
        drop(queue);
        self.changed.signal()
    }
    /// Discard outstanding PCM and interrupt native waits. The owner must
    /// join its worker before reporting that the endpoint has finished cleanup.
    pub fn stop(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        self.queue.lock().unwrap().clear();
        self.cancelled.signal()
    }
    /// Count of frames successfully written to the native render buffer.
    /// Acoustic or loopback observation is a separate measurement.
    pub fn rendered_frames(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    /// Snapshot of adaptive jitter-buffer counters for diagnostics.
    pub fn stats(&self) -> PlaybackStats {
        PlaybackStats {
            rendered_frames: self.rendered.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            target_ms: self.target_ms.load(Ordering::Relaxed),
            buffered_ms: self.buffered_ms.load(Ordering::Relaxed),
            expand_frames: self.expand_frames.load(Ordering::Relaxed),
            compress_frames: self.compress_frames.load(Ordering::Relaxed),
        }
    }

    /// Returns and resets the peak continuous-stream packet arrival gap observed
    /// since the last call. If an active underrun just occurred mid-stall before
    /// the delayed burst landed, includes the ongoing stall age (capped at 2 s)
    /// so anomaly logs capture the real stall duration immediately.
    pub fn take_max_arrival_gap_ms(&self, include_ongoing_stall: bool) -> u32 {
        let recorded = self.max_arrival_gap_ms.swap(0, Ordering::Relaxed);
        if !include_ongoing_stall {
            return recorded;
        }
        let ongoing = self
            .last_push
            .lock()
            .unwrap()
            .map(|prev| prev.elapsed().as_millis() as u32)
            .filter(|&ms| ms <= 2_000)
            .unwrap_or(0);
        recorded.max(ongoing)
    }

    /// Returns and resets the minimum WASAPI hardware padding (ms) observed
    /// during active rendering in the last telemetry window (`None` if idle).
    pub fn take_min_padding_ms(&self) -> Option<u32> {
        let min_pad = self.min_padding_ms.swap(u32::MAX, Ordering::Relaxed);
        (min_pad != u32::MAX).then_some(min_pad)
    }

    /// Returns and resets the maximum wall-clock interval (ms) between
    /// consecutive active render-loop wakeups in the last telemetry window.
    pub fn take_max_render_wake_ms(&self) -> u32 {
        self.max_render_wake_ms.swap(0, Ordering::Relaxed)
    }

    /// Summary of the opened WASAPI render endpoint's buffer size, engine
    /// period, and mix format (populated immediately before `run`'s `ready` callback).
    pub fn open_info(&self) -> Option<String> {
        self.open_info.lock().unwrap().clone()
    }

    #[cfg(test)]
    fn submit(
        &self,
        free: u32,
        scratch: &mut Vec<u8>,
        write: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        {
            let mut queue = self.queue.lock().unwrap();
            let frames = (free as usize).min(queue.frames());
            if frames == 0 || self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            scratch.resize(frames * FRAME_BYTES, 0);
            queue.fill(scratch);
        }
        write(scratch)?;
        Ok(true)
    }

    fn submit_paced(
        &self,
        free: u32,
        padding: u32,
        pacer: &mut AdaptivePacer,
        scratch: &mut Vec<u8>,
        write: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        let buffered_after = {
            let mut queue = self.queue.lock().unwrap();
            if self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            let produced = pacer.pull_into(&mut queue, free as usize, padding, scratch);
            if produced == 0 {
                return Ok(false);
            }
            padding
                .saturating_add(produced as u32)
                .saturating_add(queue.frames() as u32)
        };
        write(scratch)?;
        self.target_ms.store(pacer.target_ms(), Ordering::Relaxed);
        self.expand_frames
            .store(pacer.expand_frames(), Ordering::Relaxed);
        self.compress_frames
            .store(pacer.compress_frames(), Ordering::Relaxed);
        self.buffered_ms
            .store(buffered_after / FRAMES_PER_MS, Ordering::Relaxed);
        Ok(true)
    }
    /// Open one requested render endpoint on this MTA thread. Invoke `ready`
    /// only after opening and observing it. Device removal or default change
    /// ends the run, leaving any future selection to the owning session.
    pub fn run(&self, endpoint: Endpoint, ready: impl FnOnce()) -> Result<()> {
        ensure!(
            !self.claimed.swap(true, Ordering::AcqRel),
            "playback has already run"
        );
        let result = self.render(endpoint, ready);
        let stopped = self.stop();
        result.and(stopped)
    }

    fn render(&self, endpoint: Endpoint, ready: impl FnOnce()) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let _boost = anyremote_windows_audio::AudioThreadBoost::enter();
        let _apt = Apartment::new()?;
        // SAFETY: this render worker owns the MTA and all endpoint interfaces.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? };
        let device = match &endpoint {
            Endpoint::DefaultSpeaker => {
                // SAFETY: requesting only the default multimedia render endpoint.
                unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }?
            }
            Endpoint::Explicit(id) => {
                ensure!(
                    !id.is_empty() && id.len() <= 2048 && !id.contains('\0'),
                    "invalid render endpoint ID"
                );
                let id: Vec<_> = id.encode_utf16().chain(Some(0)).collect();
                // SAFETY: id is NUL-terminated and alive for the synchronous lookup.
                unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr())) }?
            }
        };
        let dir: IMMEndpoint = device.cast()?;
        // SAFETY: read-only query of the selected endpoint's direction.
        let flow = unsafe { dir.GetDataFlow()? };
        ensure!(flow == eRender, "configured endpoint is not a renderer");
        let changed_device = Arc::new(Event::new(true)?);
        let _watch = watch::Watch::new(
            &enumerator,
            &device,
            matches!(endpoint, Endpoint::DefaultSpeaker),
            changed_device.clone(),
        )?;
        let raw = matches!(endpoint, Endpoint::Explicit(_));
        let client = match open(&device, raw) {
            Err(error) if raw && error.code() == AUDCLNT_E_RAW_MODE_UNSUPPORTED => {
                open(&device, false)?
            }
            other => other?,
        };
        let writable = Event::new(false)?;
        // SAFETY: the event and COM interfaces live until after the stream stops.
        let (sink, capacity) = unsafe {
            client.SetEventHandle(writable.handle())?;
            (
                client.GetService::<IAudioRenderClient>()?,
                client.GetBufferSize()?,
            )
        };
        ensure!(capacity > 0, "empty WASAPI render buffer");
        let target_padding = capacity.clamp(1, TARGET_PADDING_FRAMES);
        // SAFETY: read-only WASAPI period and mix-format queries on the opened client.
        let open_summary = unsafe {
            let mut def_p = 0i64;
            let mut min_p = 0i64;
            let _ = client.GetDevicePeriod(Some(&mut def_p), Some(&mut min_p));
            let mix_desc = match client.GetMixFormat() {
                Ok(ptr) if !ptr.is_null() => {
                    let wf = *ptr;
                    let rate = wf.nSamplesPerSec;
                    let ch = wf.nChannels;
                    let bits = wf.wBitsPerSample;
                    CoTaskMemFree(Some(ptr.cast()));
                    format!("{rate}Hz/{ch}ch/{bits}bit")
                }
                _ => "unknown".to_owned(),
            };
            format!(
                "cap={}ms target_pad={}ms def_period={}us min_period={}us mix={mix_desc}",
                capacity / FRAMES_PER_MS,
                target_padding / FRAMES_PER_MS,
                def_p / 10,
                min_p / 10,
            )
        };
        *self.open_info.lock().unwrap() = Some(open_summary);
        let stream = Stream(client);
        let mut started = false;
        let mut cold_starting = true;
        let mut idle_since: Option<Instant> = None;
        let mut last_active_wake: Option<Instant> = None;
        let mut pacer = AdaptivePacer::default();
        let mut scratch = Vec::new();
        let events = [
            self.cancelled.handle(),
            changed_device.handle(),
            self.changed.handle(),
            writable.handle(),
        ];
        if !self.stopped.load(Ordering::Acquire) {
            ready();
        }
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let observed_gap = self.arrival_gap_ms.swap(0, Ordering::Relaxed);
            if observed_gap > 0 {
                pacer.observe_gap_ms(observed_gap);
                self.target_ms.store(pacer.target_ms(), Ordering::Relaxed);
            }
            // SAFETY: read current padding from our initialized shared-mode stream.
            let padding = unsafe { stream.0.GetCurrentPadding()? };
            let free = capacity
                .checked_sub(padding)
                .context("invalid WASAPI render padding")?;
            let queued = self.queue.lock().unwrap().frames();
            self.buffered_ms.store(
                padding.saturating_add(queued as u32) / FRAMES_PER_MS,
                Ordering::Relaxed,
            );
            if started && !cold_starting && !pacer.needs_prebuffer() {
                let wake_now = Instant::now();
                if let Some(prev_wake) = last_active_wake {
                    let wake_ms = wake_now
                        .saturating_duration_since(prev_wake)
                        .as_millis()
                        .min(9_999) as u32;
                    self.max_render_wake_ms
                        .fetch_max(wake_ms, Ordering::Relaxed);
                }
                last_active_wake = Some(wake_now);
                self.min_padding_ms
                    .fetch_min(padding / FRAMES_PER_MS, Ordering::Relaxed);
            } else {
                last_active_wake = None;
            }
            if started && !cold_starting && !pacer.needs_prebuffer() && padding == 0 {
                let was_warm = pacer.is_warm_resuming();
                if pacer.on_empty_ring() {
                    self.underruns.store(pacer.underruns(), Ordering::Relaxed);
                    self.target_ms.store(pacer.target_ms(), Ordering::Relaxed);
                    last_active_wake = None;
                } else if !was_warm && pacer.is_warm_resuming() {
                    if queued == 0 {
                        *self.last_push.lock().unwrap() = None;
                        self.arrival_gap_ms.store(0, Ordering::Relaxed);
                    }
                    last_active_wake = None;
                }
            }
            if started && !cold_starting && !pacer.needs_prebuffer() {
                pacer.observe_level(padding.saturating_add(queued as u32));
            }
            let mut prebuffer_wait: Option<Duration> = None;
            let desired_fill = if started && !cold_starting && !pacer.needs_prebuffer() {
                target_padding.saturating_sub(padding).min(free)
            } else {
                match pacer.check_prebuffer(queued, CAPACITY_FRAMES, Instant::now()) {
                    Ok(()) => {
                        cold_starting = false;
                        target_padding.saturating_sub(padding).min(free)
                    }
                    Err(wait) => {
                        // Overlap WASAPI/DSP/Bluetooth hardware wake-up with
                        // cold-start prebuffer accumulation on the very first
                        // arriving packet by priming one silent 10 ms quantum.
                        if !started && queued > 0 && free > 0 {
                            let prime = WAKE_PRIME_FRAMES.min(free);
                            // SAFETY: stream belongs exclusively to this MTA thread.
                            unsafe {
                                let _ = sink.GetBuffer(prime)?;
                                sink.ReleaseBuffer(prime, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                                if !self.stopped.load(Ordering::Acquire) {
                                    stream.0.Start()?;
                                    started = true;
                                }
                            }
                        }
                        prebuffer_wait = wait;
                        0
                    }
                }
            };
            let submitted = if desired_fill > 0 {
                self.submit_paced(desired_fill, padding, &mut pacer, &mut scratch, |data| {
                    let frames = (data.len() / FRAME_BYTES) as u32;
                    // SAFETY: GetBuffer grants the requested whole, interleaved stereo
                    // frames. No other worker uses this stream. Release before Start.
                    unsafe {
                        let pixels = sink.GetBuffer(frames)?;
                        let output =
                            std::slice::from_raw_parts_mut(pixels, frames as usize * FRAME_BYTES);
                        if self.stopped.load(Ordering::Acquire) {
                            sink.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                            return Ok(());
                        }
                        output.copy_from_slice(data);
                        sink.ReleaseBuffer(frames, 0)?;
                        self.rendered
                            .fetch_add(u64::from(frames), Ordering::Relaxed);
                        if !started && !self.stopped.load(Ordering::Acquire) {
                            stream.0.Start()?;
                            started = true;
                        }
                    }
                    Ok(())
                })?
            } else {
                false
            };
            let mut wait_handles: &[HANDLE] = &events;
            let wait_timeout = if submitted {
                idle_since = None;
                INFINITE
            } else if let Some(delay) = prebuffer_wait {
                idle_since = None;
                // Do not wake on every 10 ms WASAPI buffer tick while waiting
                // for prebuffer frames or short-burst flush timeout.
                wait_handles = &events[..3];
                delay.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32
            } else if started && !cold_starting && padding == 0 && queued == 0 {
                let since = *idle_since.get_or_insert_with(Instant::now);
                let elapsed = since.elapsed();
                if elapsed >= IDLE_STOP_DELAY {
                    // SAFETY: sustained silence with empty queue; stop and reset idle endpoint.
                    unsafe {
                        stream.0.Stop()?;
                        stream.0.Reset()?;
                    }
                    started = false;
                    cold_starting = true;
                    idle_since = None;
                    last_active_wake = None;
                    pacer.on_idle_stop();
                    *self.last_push.lock().unwrap() = None;
                    self.arrival_gap_ms.store(0, Ordering::Relaxed);
                    self.target_ms.store(pacer.target_ms(), Ordering::Relaxed);
                    wait_handles = &events[..3];
                    INFINITE
                } else {
                    // Exclude WASAPI's periodic `writable` event during silent
                    // warm standby so the worker sleeps at 0% CPU until the
                    // next packet arrives or `IDLE_STOP_DELAY` expires.
                    wait_handles = &events[..3];
                    IDLE_STOP_DELAY
                        .saturating_sub(elapsed)
                        .as_millis()
                        .clamp(1, u128::from(u32::MAX - 1)) as u32
                }
            } else {
                idle_since = None;
                if !started {
                    wait_handles = &events[..3];
                }
                INFINITE
            };
            // SAFETY: every handle is owned for this wait; cancellation has priority.
            let wait = unsafe { WaitForMultipleObjects(wait_handles, false, wait_timeout) };
            match wait {
                x if x == WAIT_OBJECT_0 => return Ok(()),
                x if x.0 == WAIT_OBJECT_0.0 + 1 => return Err(RenderEndpointChanged.into()),
                x if x.0 == WAIT_OBJECT_0.0 + 2 || x.0 == WAIT_OBJECT_0.0 + 3 => {}
                x if x == WAIT_TIMEOUT => {}
                _ => anyhow::bail!("render wait failed"),
            }
        }
    }
}

fn open(device: &IMMDevice, raw: bool) -> windows::core::Result<IAudioClient> {
    let props = AudioClientProperties {
        cbSize: size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        // Use `AudioCategory_Media` for continuous remote speaker playback so
        // Windows 11 ARM64 / Qualcomm audio engines do not power-coalesce or
        // deprioritize render callbacks like `AudioCategory_Other`.
        eCategory: if raw {
            AudioCategory_Other
        } else {
            AudioCategory_Media
        },
        Options: if raw {
            AUDCLNT_STREAMOPTIONS_RAW
        } else {
            AUDCLNT_STREAMOPTIONS_NONE
        },
    };
    let format = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 192_000,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: initialize a fresh client with local PCM and property descriptors
    // valid for the call; Windows owns any device format conversion.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
        client
            .cast::<IAudioClient2>()?
            .SetClientProperties(&props)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            RENDER_BUFFER_100NS,
            0,
            &format,
            None,
        )?;
        if !raw
            && let Ok(session) = client.GetService::<IAudioSessionControl>()
            && let Ok(session2) = session.cast::<IAudioSessionControl2>()
        {
            // Opt remote speaker playback out of client-side Windows
            // Communications auto-ducking so remote audio is not attenuated or
            // muted on the client when a microphone stream opens.
            let _ = session2.SetDuckingPreference(true);
        }
        Ok(client)
    }
}
struct Stream(IAudioClient);
impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: cleanup on the same MTA thread; Reset also discards device padding.
        unsafe {
            let _ = self.0.Stop();
            let _ = self.0.Reset();
        }
    }
}
struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: the current rendering thread balances one initialization in Drop.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: all WASAPI objects have been dropped on the initializing thread.
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};
    #[test]
    fn blocked_native_writer_cannot_delay_revocation_or_accept_additional_pcm() {
        let sink = Arc::new(Playback::new().unwrap());
        sink.push(&[7; 40]).unwrap();
        let (entered, wait) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let writer = sink.clone();
        let worker = thread::spawn(move || {
            writer
                .submit(10, &mut Vec::new(), |_| {
                    entered.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(())
                })
                .unwrap()
        });
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        sink.stop().unwrap();
        assert!(sink.push(&[0; 4]).is_err());
        release.send(()).unwrap();
        assert!(worker.join().unwrap());
    }
}
