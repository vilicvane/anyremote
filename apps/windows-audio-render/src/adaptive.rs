//! Adaptive jitter buffer, micro clock-drift resampling, and zero-click
//! underrun recovery for 48 kHz stereo PCM16 playback.
//!
//! Keeps WASAPI's hardware buffer modest (~40 ms) while dynamically managing
//! total end-to-end playback cushion (`wasapi_padding + queue_frames`) between
//! 60 ms (normal LAN/Wi-Fi, lip-sync friendly) and 160 ms (congested Wi-Fi
//! bursts). Small level drift or partial jitter dips are silently absorbed via
//! an inaudible ±0.8% linear micro-resampler without dropping chunks or waiting
//! for an underrun.

use crate::queue::{FRAME_BYTES, Queue};
use std::time::{Duration, Instant};

pub(super) const FRAMES_PER_MS: u32 = 48;
/// Default steady-state total cushion (WASAPI padding + queue). 85 ms stays
/// well within lip-sync tolerance while absorbing routine Wi-Fi contention
/// spikes without a first-spike underrun.
pub(super) const MIN_TARGET_MS: u32 = 85;
/// Adaptive ceiling under heavy Wi-Fi / Tailscale jitter bursts.
pub(super) const MAX_TARGET_MS: u32 = 185;
const TARGET_STEP_UP_MS: u32 = 30;
const TARGET_STEP_DOWN_MS: u32 = 10;
/// 30 seconds of clean rendered audio before stepping target back down.
const DECAY_CLEAN_FRAMES: u64 = 48_000 * 30;
/// 3 seconds cooldown between proactive low-water target bumps.
const PROACTIVE_BUMP_COOLDOWN_FRAMES: u64 = 48_000 * 3;
/// Low-water mark that triggers a proactive cushion increase before underrun.
const LOW_WATER_MS: u32 = 30;
/// Deadband around target depth where PCM passes through bit-exact (1.0x).
const DEADBAND_LOW_MS: u32 = 5;
const DEADBAND_HIGH_MS: u32 = 25;
const EXCESS_CATCHUP_MS: u32 = 90;

const SLOW_STEP: f64 = 0.990;
const FAST_STEP: f64 = 1.008;
const CATCHUP_STEP: f64 = 1.020;
const PHASE_SETTLE_STEP: f64 = 0.008;

/// 2 ms linear ramp on underrun resume to eliminate audible clicks.
const FADE_IN_FRAMES: u32 = FRAMES_PER_MS * 2;
/// Matches host `SilenceGate::SILENCE_PEAK_THRESHOLD` (~-78 dBFS).
const SILENCE_PEAK_THRESHOLD: u16 = 4;
/// 100 ms of trailing silence distinguishes legitimate pause/stop from real underrun.
const SILENT_TAIL_FRAMES: u32 = FRAMES_PER_MS * 100;
/// Initial pre-roll on cold start from idle/silence (matches `MIN_TARGET_MS`
/// so steady state begins centered at 85 ms instead of at the deadband floor).
const INITIAL_PREBUFFER_MS: u32 = 85;
/// Fast resume cushion after an unavoidable extreme spike underrun so audible
/// silence stays brief while micro-resampling rebuilds full `target_ms`.
const REBUFFER_RESUME_MS: u32 = 35;
/// Flush a short UI burst (e.g. a 20 ms notification sound) once no new audio
/// has entered the prebuffer for 40 ms, without prematurely cutting off an
/// actively filling continuous stream before it reaches `INITIAL_PREBUFFER_MS`.
const COLD_START_QUIET_FLUSH_MS: u64 = 40;
const COLD_START_MAX_WAIT_MS: u64 = 120;

pub(super) struct AdaptivePacer {
    target_ms: u32,
    rebuffering: bool,
    prebuffer_since: Option<Instant>,
    prebuffer_last_growth: Option<(usize, Instant)>,
    underruns: u64,
    clean_frames: u64,
    since_last_bump_frames: u64,
    silent_tail_frames: u32,
    prev_sample: [i16; 2],
    has_prev: bool,
    phase: f64,
    fade_in_pos: u32,
    last_arrival: Option<Instant>,
}

impl Default for AdaptivePacer {
    fn default() -> Self {
        Self {
            target_ms: MIN_TARGET_MS,
            rebuffering: false,
            prebuffer_since: None,
            prebuffer_last_growth: None,
            underruns: 0,
            clean_frames: 0,
            since_last_bump_frames: PROACTIVE_BUMP_COOLDOWN_FRAMES,
            silent_tail_frames: SILENT_TAIL_FRAMES,
            prev_sample: [0, 0],
            has_prev: false,
            phase: 0.0,
            fade_in_pos: FADE_IN_FRAMES,
            last_arrival: None,
        }
    }
}

impl AdaptivePacer {
    /// Observe an incoming packet arrival timestamp so sudden Wi-Fi/Tailscale
    /// burst pauses proactively widen `target_ms` via inaudible slow-play
    /// before the hardware ring runs dry.
    pub fn observe_arrival(&mut self, now: Instant) {
        if let Some(prev) = self.last_arrival {
            let gap_ms = now.saturating_duration_since(prev).as_millis() as u32;
            self.observe_gap_ms(gap_ms);
        }
        self.last_arrival = Some(now);
    }

    /// Observe an explicit inter-arrival gap in milliseconds measured on the
    /// packet producer thread.
    pub fn observe_gap_ms(&mut self, gap_ms: u32) {
        // Ignore genuine app silence pauses (>= 300 ms); react to network
        // stall bursts (35..280 ms) by raising target above the burst peak.
        if (35..=280).contains(&gap_ms) {
            let desired = (gap_ms.saturating_add(35)).clamp(MIN_TARGET_MS, MAX_TARGET_MS);
            if desired > self.target_ms {
                self.target_ms = desired;
                self.clean_frames = 0;
                self.since_last_bump_frames = 0;
            }
        }
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    pub fn is_rebuffering(&self) -> bool {
        self.rebuffering
    }

    /// Required queued frames before starting (or resuming after an underrun).
    pub fn prebuffer_frames(&self, max_queue_frames: usize) -> usize {
        let ms = if self.rebuffering {
            REBUFFER_RESUME_MS
        } else {
            INITIAL_PREBUFFER_MS
        };
        let desired = (ms * FRAMES_PER_MS) as usize;
        let cap = max_queue_frames.saturating_sub((FRAMES_PER_MS * 20) as usize);
        desired.min(cap.max(1)).max(1)
    }

    /// Whether a waiting (cold-start or rebuffering) stream should begin
    /// pulling frames now, or else how long to wait before flushing a short burst.
    pub fn check_prebuffer(
        &mut self,
        queued_frames: usize,
        max_queue_frames: usize,
        now: Instant,
    ) -> Result<(), Option<Duration>> {
        if queued_frames == 0 {
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Err(None);
        }
        let needed = self.prebuffer_frames(max_queue_frames);
        if queued_frames >= needed {
            self.rebuffering = false;
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Ok(());
        }
        let since = *self.prebuffer_since.get_or_insert(now);
        let last_growth = match self.prebuffer_last_growth {
            Some((prev_frames, at)) if prev_frames == queued_frames => at,
            _ => {
                self.prebuffer_last_growth = Some((queued_frames, now));
                now
            }
        };
        let quiet_for = now.saturating_duration_since(last_growth);
        let quiet_limit = Duration::from_millis(COLD_START_QUIET_FLUSH_MS);
        let total_limit = Duration::from_millis(if self.rebuffering {
            u64::from(REBUFFER_RESUME_MS) + COLD_START_QUIET_FLUSH_MS
        } else {
            COLD_START_MAX_WAIT_MS
        });
        let total_elapsed = now.saturating_duration_since(since);
        if quiet_for >= quiet_limit || total_elapsed >= total_limit {
            self.rebuffering = false;
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Ok(());
        }
        let rem_quiet = quiet_limit.saturating_sub(quiet_for);
        let rem_total = total_limit.saturating_sub(total_elapsed);
        Err(Some(rem_quiet.min(rem_total)))
    }

    /// Called when the WASAPI render ring hits zero while `started == true` and
    /// `queue` is empty. Returns `true` if this was a genuine active-audio
    /// underrun (and enters brief rebuffering with fade-in), or `false` if the
    /// stream had already faded into trailing silence.
    pub fn on_empty_ring(&mut self) -> bool {
        if self.rebuffering {
            return false;
        }
        if self.silent_tail_frames >= SILENT_TAIL_FRAMES {
            return false;
        }
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
        self.clean_frames = 0;
        self.since_last_bump_frames = 0;
        self.rebuffering = true;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.fade_in_pos = 0;
        self.phase = 0.0;
        self.prev_sample = [0, 0];
        self.has_prev = false;
        true
    }

    /// Reset transient state when WASAPI stops after prolonged idle silence.
    pub fn on_idle_stop(&mut self) {
        self.rebuffering = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.phase = 0.0;
        self.prev_sample = [0, 0];
        self.has_prev = false;
        self.fade_in_pos = FADE_IN_FRAMES;
        self.silent_tail_frames = SILENT_TAIL_FRAMES;
        self.last_arrival = None;
    }

    /// Select playback ratio for the current total buffered depth.
    pub fn playback_step(&self, total_buffered_frames: u32) -> f64 {
        let level_ms = total_buffered_frames / FRAMES_PER_MS;
        if level_ms < self.target_ms.saturating_sub(DEADBAND_LOW_MS) {
            SLOW_STEP
        } else if level_ms > self.target_ms + EXCESS_CATCHUP_MS {
            CATCHUP_STEP
        } else if level_ms > self.target_ms + DEADBAND_HIGH_MS {
            FAST_STEP
        } else {
            1.0
        }
    }

    /// Pull up to `max_out_frames` stereo frames from `queue` into `out`,
    /// applying adaptive micro-resampling and optional fade-in.
    pub fn pull_into(
        &mut self,
        queue: &mut Queue,
        max_out_frames: usize,
        wasapi_padding_frames: u32,
        out: &mut Vec<u8>,
    ) -> usize {
        out.clear();
        if max_out_frames == 0 || queue.frames() == 0 {
            return 0;
        }
        let total_frames = wasapi_padding_frames.saturating_add(queue.frames() as u32);

        // Proactively widen the jitter cushion if active playback dips close to empty
        // so the 0.992x resampler refills headroom before an audible underrun occurs.
        if total_frames < LOW_WATER_MS * FRAMES_PER_MS
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.since_last_bump_frames >= PROACTIVE_BUMP_COOLDOWN_FRAMES
        {
            self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
            self.clean_frames = 0;
            self.since_last_bump_frames = 0;
        }

        let step = self.playback_step(total_frames);
        let fast_path =
            step == 1.0 && self.phase == 0.0 && self.fade_in_pos >= FADE_IN_FRAMES;

        let produced = if fast_path {
            let frames = max_out_frames.min(queue.frames());
            out.resize(frames * FRAME_BYTES, 0);
            queue.fill(out);
            if frames > 0 {
                let tail = &out[(frames - 1) * FRAME_BYTES..];
                self.prev_sample = [
                    i16::from_le_bytes([tail[0], tail[1]]),
                    i16::from_le_bytes([tail[2], tail[3]]),
                ];
                self.has_prev = true;
            }
            self.observe_silence_bytes(out);
            frames
        } else {
            out.reserve(max_out_frames * FRAME_BYTES);
            let mut written = 0usize;
            while written < max_out_frames {
                let frame = if step == 1.0 && self.phase == 0.0 {
                    let Some(next) = queue.pop_frame() else {
                        break;
                    };
                    self.prev_sample = next;
                    self.has_prev = true;
                    next
                } else {
                    if !self.has_prev {
                        let Some(first) = queue.pop_frame() else {
                            break;
                        };
                        self.prev_sample = first;
                        self.has_prev = true;
                    }
                    // When back inside the deadband with residual fractional phase,
                    // smoothly converge phase to 0.0 so we return to bit-exact 1.0x.
                    let effective_step = if step == 1.0 {
                        if self.phase > 0.5 {
                            1.0 + PHASE_SETTLE_STEP.min(1.0 - self.phase)
                        } else {
                            1.0 - PHASE_SETTLE_STEP.min(self.phase)
                        }
                    } else {
                        step
                    };
                    self.phase += effective_step;
                    let mut starved = false;
                    while self.phase >= 1.0 {
                        let Some(next) = queue.pop_frame() else {
                            // Undo this step so we do not invent samples past EOF.
                            self.phase -= effective_step;
                            starved = true;
                            break;
                        };
                        self.prev_sample = next;
                        self.phase -= 1.0;
                    }
                    if starved {
                        break;
                    }
                    if self.phase.abs() < 1e-6 {
                        self.phase = 0.0;
                    }
                    let next = queue.peek_frame(0).unwrap_or(self.prev_sample);
                    let frac = self.phase;
                    [
                        interpolate(self.prev_sample[0], next[0], frac),
                        interpolate(self.prev_sample[1], next[1], frac),
                    ]
                };

                let frame = if self.fade_in_pos < FADE_IN_FRAMES {
                    let gain = f64::from(self.fade_in_pos) / f64::from(FADE_IN_FRAMES);
                    self.fade_in_pos += 1;
                    [
                        (f64::from(frame[0]) * gain).round() as i16,
                        (f64::from(frame[1]) * gain).round() as i16,
                    ]
                } else {
                    frame
                };

                self.observe_silence_frame(frame);
                out.extend_from_slice(&frame[0].to_le_bytes());
                out.extend_from_slice(&frame[1].to_le_bytes());
                written += 1;
            }
            written
        };

        if produced > 0 {
            self.since_last_bump_frames =
                self.since_last_bump_frames.saturating_add(produced as u64);
            self.clean_frames = self.clean_frames.saturating_add(produced as u64);
            if self.clean_frames >= DECAY_CLEAN_FRAMES {
                self.clean_frames = 0;
                if self.target_ms > MIN_TARGET_MS {
                    self.target_ms = self
                        .target_ms
                        .saturating_sub(TARGET_STEP_DOWN_MS)
                        .max(MIN_TARGET_MS);
                }
            }
        }
        produced
    }

    fn observe_silence_frame(&mut self, frame: [i16; 2]) {
        if frame[0].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
            && frame[1].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
        {
            self.silent_tail_frames = self.silent_tail_frames.saturating_add(1).min(SILENT_TAIL_FRAMES);
        } else {
            self.silent_tail_frames = 0;
        }
    }

    fn observe_silence_bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.as_chunks::<4>().0 {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]);
            let r = i16::from_le_bytes([chunk[2], chunk[3]]);
            self.observe_silence_frame([l, r]);
        }
    }
}

fn interpolate(a: i16, b: i16, frac: f64) -> i16 {
    (f64::from(a) + (f64::from(b) - f64::from(a)) * frac)
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Deterministic headless model of the production WASAPI render loop
/// (`Queue` + `AdaptivePacer` + 40 ms hardware ring) for automated network
/// benchmarks and audio-glitch regression testing.
pub struct SoftwareSink {
    queue: Queue,
    pacer: AdaptivePacer,
    ring_capacity: u32,
    target_padding: u32,
    ring_pcm: std::collections::VecDeque<u8>,
    started: bool,
    rendered_frames: u64,
    silence_fill_frames: u64,
    overrun_dropped_frames: u64,
    scratch: Vec<u8>,
}

/// Telemetry emitted by one 10 ms render tick of [`SoftwareSink`].
#[derive(Clone, Copy, Debug)]
pub struct SinkTick {
    /// Total buffered depth (`wasapi_padding + queue_frames`) in milliseconds.
    pub buffered_ms: u32,
    /// Current adaptive jitter-buffer target in milliseconds.
    pub target_ms: u32,
    /// Cumulative active-audio underruns observed so far.
    pub underruns: u64,
    /// Whether this tick output zero-filled silence while active playback was starved.
    pub starved: bool,
}

impl Default for SoftwareSink {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftwareSink {
    /// Create a fresh headless sink mirroring `Playback::render` (150 ms ring,
    /// 40 ms target hardware padding, 320 ms queue capacity).
    pub fn new() -> Self {
        let ring_capacity = FRAMES_PER_MS * 150;
        let target_padding = FRAMES_PER_MS * 40;
        Self {
            queue: Queue::default(),
            pacer: AdaptivePacer::default(),
            ring_capacity,
            target_padding,
            ring_pcm: std::collections::VecDeque::with_capacity(
                ring_capacity as usize * FRAME_BYTES,
            ),
            started: false,
            rendered_frames: 0,
            silence_fill_frames: 0,
            overrun_dropped_frames: 0,
            scratch: Vec::new(),
        }
    }

    /// Push decoded 48 kHz stereo PCM16 bytes into the jitter queue.
    pub fn push(&mut self, pcm: &[u8]) -> anyhow::Result<()> {
        self.pacer.observe_arrival(Instant::now());
        let incoming_frames = pcm.len() / FRAME_BYTES;
        let before = self.queue.frames();
        self.queue.push(pcm)?;
        let after = self.queue.frames();
        let expected = before.saturating_add(incoming_frames);
        if expected > after {
            self.overrun_dropped_frames = self
                .overrun_dropped_frames
                .saturating_add((expected - after) as u64);
        }
        Ok(())
    }

    /// Advance the simulated WASAPI device clock by `tick_frames` (typically
    /// 480 frames = 10 ms at 48 kHz), pulling paced PCM into the hardware ring
    /// and emitting the exact `tick_frames` stereo PCM16 frames heard at the speaker.
    pub fn render_tick(
        &mut self,
        now: Instant,
        tick_frames: usize,
        speaker_out: &mut Vec<i16>,
    ) -> SinkTick {
        let padding = (self.ring_pcm.len() / FRAME_BYTES) as u32;
        let free = self.ring_capacity.saturating_sub(padding);
        let queued = self.queue.frames();

        if self.started && padding == 0 && queued == 0 {
            let _ = self.pacer.on_empty_ring();
        }

        let ready_to_pull = (self.started && !self.pacer.is_rebuffering())
            || self
                .pacer
                .check_prebuffer(queued, crate::queue::CAPACITY_FRAMES, now)
                .is_ok();
        let desired_fill = if ready_to_pull {
            self.target_padding.saturating_sub(padding).min(free)
        } else {
            0
        };

        if desired_fill > 0 {
            let produced =
                self.pacer
                    .pull_into(&mut self.queue, desired_fill as usize, padding, &mut self.scratch);
            if produced > 0 {
                self.ring_pcm.extend(&self.scratch);
                self.rendered_frames = self.rendered_frames.saturating_add(produced as u64);
                self.started = true;
            }
        }

        let buffered_after =
            ((self.ring_pcm.len() / FRAME_BYTES) as u32).saturating_add(self.queue.frames() as u32);
        let mut starved = false;

        if self.started {
            let available_frames = self.ring_pcm.len() / FRAME_BYTES;
            let take_frames = available_frames.min(tick_frames);
            for _ in 0..take_frames {
                let l = i16::from_le_bytes([
                    self.ring_pcm.pop_front().unwrap(),
                    self.ring_pcm.pop_front().unwrap(),
                ]);
                let r = i16::from_le_bytes([
                    self.ring_pcm.pop_front().unwrap(),
                    self.ring_pcm.pop_front().unwrap(),
                ]);
                speaker_out.push(l);
                speaker_out.push(r);
            }
            if take_frames < tick_frames {
                let missing = tick_frames - take_frames;
                starved = true;
                self.silence_fill_frames = self.silence_fill_frames.saturating_add(missing as u64);
                for _ in 0..missing {
                    speaker_out.push(0);
                    speaker_out.push(0);
                }
            }
        }

        SinkTick {
            buffered_ms: buffered_after / FRAMES_PER_MS,
            target_ms: self.pacer.target_ms(),
            underruns: self.pacer.underruns(),
            starved,
        }
    }

    /// Total frames submitted to the simulated hardware ring.
    pub fn rendered_frames(&self) -> u64 {
        self.rendered_frames
    }

    /// Total zero-filled frames emitted due to hardware ring starvation after start.
    pub fn silence_fill_frames(&self) -> u64 {
        self.silence_fill_frames
    }

    /// Total frames dropped due to jitter-queue capacity overrun.
    pub fn overrun_dropped_frames(&self) -> u64 {
        self.overrun_dropped_frames
    }

    /// Total active-audio underruns recorded by [`AdaptivePacer`].
    pub fn underruns(&self) -> u64 {
        self.pacer.underruns()
    }

    /// Current adaptive target depth in milliseconds.
    pub fn target_ms(&self) -> u32 {
        self.pacer.target_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_bytes(frames: usize, amplitude: i16) -> Vec<u8> {
        (0..frames)
            .flat_map(|i| {
                let s = ((i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin()
                    * f64::from(amplitude)) as i16;
                [s, s].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect()
    }

    #[test]
    fn deadband_passes_through_bit_exact_and_low_level_builds_cushion() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let pcm = tone_bytes(480 * 4, 8000);
        queue.push(&pcm).unwrap();

        // Total buffered = 45 ms padding + 40 ms queue = 85 ms (inside 85ms deadband [80, 110]).
        let mut out = Vec::new();
        let n = pacer.pull_into(&mut queue, 480, 48 * 45, &mut out);
        assert_eq!(n, 480);
        assert_eq!(out, &pcm[..480 * FRAME_BYTES]);

        // Low level (20 ms total < 80 - 8) slows slightly (0.990x) so fewer input
        // frames are consumed than output frames produced, rebuilding cushion.
        let mut q2 = Queue::default();
        q2.push(&tone_bytes(480 * 3, 8000)).unwrap();
        let before = q2.frames();
        let produced = pacer.pull_into(&mut q2, 480 * 2, 0, &mut out);
        assert_eq!(produced, 480 * 2);
        let consumed = before - q2.frames();
        assert!(
            consumed < produced,
            "slow micro-resampling must consume fewer source frames ({consumed}) than output ({produced})"
        );
    }

    #[test]
    fn active_underrun_steps_up_target_rebuffers_and_fades_in_while_silence_does_not() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();

        // Pure silence tail hitting empty ring is NOT a network underrun.
        queue.push(&vec![0u8; 480 * 12 * FRAME_BYTES]).unwrap();
        pacer.pull_into(&mut queue, 480 * 12, 48 * 40, &mut out);
        assert!(!pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 0);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);

        // Active tone hitting empty ring IS a real underrun -> bump target & rebuffer.
        queue.push(&tone_bytes(480 * 2, 12000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 1);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS + TARGET_STEP_UP_MS);
        assert!(pacer.is_rebuffering());

        // Rebuffering resumes promptly once 35 ms is queued while micro-resampling
        // rebuilds the full target cushion without a 100 ms dead-silence blackout.
        let now = Instant::now();
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, now).is_err());
        assert!(pacer.check_prebuffer(48 * 40, 48 * 320, now).is_ok());
        assert!(!pacer.is_rebuffering());

        // First frame after underrun starts at zero gain (smooth 2 ms fade-in).
        queue.push(&vec![0x7f; 480 * FRAME_BYTES]).unwrap();
        let produced = pacer.pull_into(&mut queue, 480, 48 * 40, &mut out);
        assert_eq!(produced, 480);
        let first_l = i16::from_le_bytes([out[0], out[1]]);
        let later_l = i16::from_le_bytes([out[200 * 4], out[200 * 4 + 1]]);
        assert_eq!(first_l, 0);
        assert!(later_l > 10_000);
    }

    #[test]
    fn short_cold_start_burst_flushes_after_bounded_delay() {
        let mut pacer = AdaptivePacer::default();
        let t0 = Instant::now();
        // A 20 ms UI click sits below 80 ms cold-start prebuffer, then flushes at 45 ms.
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(20))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(50))
                .is_ok()
        );
    }

    #[test]
    fn sustained_clean_playback_decays_target_back_down() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        queue.push(&tone_bytes(480 * 2, 8000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.target_ms(), 115);
        pacer.rebuffering = false;

        // 30 seconds of clean 10 ms pulls decays target from 115 ms -> 105 ms.
        let chunk = tone_bytes(480, 8000);
        for _ in 0..3_000 {
            queue.push(&chunk).unwrap();
            pacer.pull_into(&mut queue, 480, 48 * 85, &mut out);
        }
        assert_eq!(pacer.target_ms(), 105);
    }
}
