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
/// Default steady-state total cushion (WASAPI padding + queue).
pub(super) const MIN_TARGET_MS: u32 = 60;
/// Adaptive ceiling under heavy Wi-Fi / Tailscale jitter bursts.
pub(super) const MAX_TARGET_MS: u32 = 160;
const TARGET_STEP_UP_MS: u32 = 30;
const TARGET_STEP_DOWN_MS: u32 = 10;
/// 30 seconds of clean rendered audio before stepping target back down.
const DECAY_CLEAN_FRAMES: u64 = 48_000 * 30;
/// 3 seconds cooldown between proactive low-water target bumps.
const PROACTIVE_BUMP_COOLDOWN_FRAMES: u64 = 48_000 * 3;
/// Low-water mark that triggers a proactive cushion increase before underrun.
const LOW_WATER_MS: u32 = 15;
/// Deadband around target depth where PCM passes through bit-exact (1.0x).
const DEADBAND_LOW_MS: u32 = 15;
const DEADBAND_HIGH_MS: u32 = 25;
const EXCESS_CATCHUP_MS: u32 = 90;

const SLOW_STEP: f64 = 0.992;
const FAST_STEP: f64 = 1.008;
const CATCHUP_STEP: f64 = 1.020;
const PHASE_SETTLE_STEP: f64 = 0.008;

/// 2 ms linear ramp on underrun resume to eliminate audible clicks.
const FADE_IN_FRAMES: u32 = FRAMES_PER_MS * 2;
/// Matches host `SilenceGate::SILENCE_PEAK_THRESHOLD` (~-78 dBFS).
const SILENCE_PEAK_THRESHOLD: u16 = 4;
/// 100 ms of trailing silence distinguishes legitimate pause/stop from real underrun.
const SILENT_TAIL_FRAMES: u32 = FRAMES_PER_MS * 100;
/// Initial pre-roll on cold start from idle/silence.
const INITIAL_PREBUFFER_MS: u32 = 50;
/// Max time to hold a short UI burst (< prebuffer) on cold start before flushing.
const COLD_START_FLUSH_MS: u64 = 40;

pub(super) struct AdaptivePacer {
    target_ms: u32,
    rebuffering: bool,
    prebuffer_since: Option<Instant>,
    underruns: u64,
    clean_frames: u64,
    since_last_bump_frames: u64,
    silent_tail_frames: u32,
    prev_sample: [i16; 2],
    has_prev: bool,
    phase: f64,
    fade_in_pos: u32,
}

impl Default for AdaptivePacer {
    fn default() -> Self {
        Self {
            target_ms: MIN_TARGET_MS,
            rebuffering: false,
            prebuffer_since: None,
            underruns: 0,
            clean_frames: 0,
            since_last_bump_frames: PROACTIVE_BUMP_COOLDOWN_FRAMES,
            silent_tail_frames: SILENT_TAIL_FRAMES,
            prev_sample: [0, 0],
            has_prev: false,
            phase: 0.0,
            fade_in_pos: FADE_IN_FRAMES,
        }
    }
}

impl AdaptivePacer {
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
            self.target_ms.saturating_sub(10).max(INITIAL_PREBUFFER_MS)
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
            return Err(None);
        }
        let needed = self.prebuffer_frames(max_queue_frames);
        if queued_frames >= needed {
            self.rebuffering = false;
            self.prebuffer_since = None;
            return Ok(());
        }
        let since = *self.prebuffer_since.get_or_insert(now);
        let flush_after = Duration::from_millis(if self.rebuffering {
            u64::from(self.target_ms) + COLD_START_FLUSH_MS
        } else {
            COLD_START_FLUSH_MS
        });
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= flush_after {
            self.rebuffering = false;
            self.prebuffer_since = None;
            return Ok(());
        }
        Err(Some(flush_after - elapsed))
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
        self.phase = 0.0;
        self.prev_sample = [0, 0];
        self.has_prev = false;
        self.fade_in_pos = FADE_IN_FRAMES;
        self.silent_tail_frames = SILENT_TAIL_FRAMES;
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

        // Total buffered = 30 ms padding + 40 ms queue = 70 ms (inside 60ms deadband [45, 85]).
        let mut out = Vec::new();
        let n = pacer.pull_into(&mut queue, 480, 48 * 30, &mut out);
        assert_eq!(n, 480);
        assert_eq!(out, &pcm[..480 * FRAME_BYTES]);

        // Low level (20 ms total < 60 - 15) slows slightly (0.992x) so fewer input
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

        // Rebuffering waits until queue reaches target cushion (~80 ms for target=90 ms).
        let now = Instant::now();
        assert!(pacer.check_prebuffer(48 * 30, 48 * 320, now).is_err());
        assert!(pacer.check_prebuffer(48 * 85, 48 * 320, now).is_ok());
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
        // A 20 ms UI click sits below 50 ms cold-start prebuffer, then flushes at 40 ms.
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(20))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(45))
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
        assert_eq!(pacer.target_ms(), 90);
        pacer.rebuffering = false;

        // 30 seconds of clean 10 ms pulls decays target from 90 ms -> 80 ms.
        let chunk = tone_bytes(480, 8000);
        for _ in 0..3_000 {
            queue.push(&chunk).unwrap();
            pacer.pull_into(&mut queue, 480, 48 * 60, &mut out);
        }
        assert_eq!(pacer.target_ms(), 80);
    }
}
