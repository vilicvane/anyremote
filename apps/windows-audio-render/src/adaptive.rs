//! Adaptive jitter buffer, pitch-preserving WSOLA time-scale regulation, and
//! zero-click underrun recovery for 48 kHz stereo PCM16 playback.
//!
//! Keeps WASAPI's hardware buffer modest (~40 ms) while dynamically managing
//! total end-to-end playback cushion (`wasapi_padding + queue_frames`) between
//! 85 ms (normal LAN/Wi-Fi, lip-sync friendly) and 185 ms (congested Wi-Fi
//! bursts). Inside the wide hysteresis deadband PCM passes through bit-exact
//! untouched; when cushion must expand or compress after a network burst or
//! long-term clock drift, pitch-preserving Waveform Similarity Overlap-Add
//! (WSOLA) splices at the stereo pitch period so musical pitch stays locked at
//! exact `0 cents` with zero audible tape-drag or clicks.

use crate::queue::{FRAME_BYTES, Queue};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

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

/// Hysteresis band around `target_ms`: steady-state Wi-Fi arrival jitter stays
/// bit-exact (`1.0x`) without triggering any time-scale modification.
const EXPAND_BELOW_MS: u32 = 25;
const COMPRESS_ABOVE_MS: u32 = 50;
const COMPRESS_EXIT_ABOVE_MS: u32 = 15;
const URGENT_COMPRESS_ABOVE_MS: u32 = 110;

/// WSOLA pitch-period search and Hann crossfade parameters at 48 kHz.
/// `OVERLAP_FRAMES = 216` (4.5 ms) and `MIN_LAG..=MAX_LAG = 216..=672`
/// (4.5..14.0 ms, 71..222 Hz fundamental and integer harmonics of all higher
/// musical notes, including exact common multiples of 440/660 Hz).
const OVERLAP_FRAMES: usize = 216;
const MIN_LAG_FRAMES: usize = OVERLAP_FRAMES;
const MAX_LAG_FRAMES: usize = 672;
const HISTORY_CAPACITY_FRAMES: usize = MAX_LAG_FRAMES + OVERLAP_FRAMES;
const SILENCE_SPLICE_FRAMES: usize = 384; // 8 ms
const COARSE_STEP: usize = 4;
const SPLICE_COOLDOWN_FRAMES: usize = FRAMES_PER_MS as usize * 60;
const URGENT_SPLICE_COOLDOWN_FRAMES: usize = FRAMES_PER_MS as usize * 20;
const TRANSIENT_NCC_FLOOR: f64 = 0.62;
const MAX_TRANSIENT_DEFERS: u8 = 6;
const QUIET_SPLICE_PEAK: u16 = 24;

/// 2 ms linear ramp on underrun resume to eliminate audible clicks.
const FADE_IN_FRAMES: u32 = FRAMES_PER_MS * 2;
/// Matches host `SilenceGate::SILENCE_PEAK_THRESHOLD` (~-78 dBFS).
const SILENCE_PEAK_THRESHOLD: u16 = 4;
/// 100 ms of trailing silence distinguishes legitimate pause/stop from real underrun.
const SILENT_TAIL_FRAMES: u32 = FRAMES_PER_MS * 100;
/// Initial pre-roll on cold start from idle/silence. Kept compact (40 ms,
/// matching the `ARO2` `N-3` burst-recovery window) so playback begins
/// promptly while pitch-preserving WSOLA expands cushion to `MIN_TARGET_MS`
/// seamlessly during steady audio.
const INITIAL_PREBUFFER_MS: u32 = 40;
/// Fast resume cushion after an unavoidable extreme spike underrun so audible
/// silence stays brief while WSOLA rebuilds full `target_ms` at exact pitch.
const REBUFFER_RESUME_MS: u32 = 35;
/// Flush a short UI burst (e.g. a 20 ms notification sound) once no new audio
/// has entered the prebuffer for 30 ms, without prematurely cutting off an
/// actively filling continuous stream before it reaches `INITIAL_PREBUFFER_MS`.
const COLD_START_QUIET_FLUSH_MS: u64 = 30;
const COLD_START_MAX_WAIT_MS: u64 = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegulationMode {
    Normal,
    Expand,
    Compress,
}

pub(super) struct AdaptivePacer {
    target_ms: u32,
    mode: RegulationMode,
    rebuffering: bool,
    /// True after a clean trailing-silence drain during warm WASAPI standby so
    /// resuming playback (e.g. next track or unpause) rebuilds `INITIAL_PREBUFFER_MS`
    /// cleanly instead of draining the first 10 ms packet directly into an empty ring.
    warm_resuming: bool,
    prebuffer_since: Option<Instant>,
    prebuffer_last_growth: Option<(usize, Instant)>,
    underruns: u64,
    wsola_expands: u64,
    wsola_compresses: u64,
    clean_frames: u64,
    since_last_bump_frames: u64,
    silent_tail_frames: u32,
    fade_in_pos: u32,
    last_arrival: Option<Instant>,
    /// Most recently emitted stereo frames (up to `MAX_LAG_FRAMES`) used as
    /// source history for phase-coherent WSOLA expansion.
    history: VecDeque<[i16; 2]>,
    /// Queued WSOLA-synthesized splice frames awaiting drain to the output ring.
    pending_splice: VecDeque<[i16; 2]>,
    /// Clean source frames remaining before another WSOLA splice may trigger.
    splice_cooldown: usize,
    /// Consecutive transient defers when NCC was below `TRANSIENT_NCC_FLOOR`.
    transient_defers: u8,
    /// Caps emergency history-only WSOLA extrapolation to one pitch period per
    /// active arrival so brief late-packet dips stay click-free while real
    /// stream pauses still stop cleanly.
    tail_bridge_used: bool,
    /// Scratch buffer reused across WSOLA searches (zero per-splice allocation).
    wsola_buf: Vec<[i16; 2]>,
    /// Precomputed raised-cosine Hann fade weights (`0..OVERLAP_FRAMES`).
    hann: Vec<f64>,
}

impl Default for AdaptivePacer {
    fn default() -> Self {
        let hann = (0..OVERLAP_FRAMES)
            .map(|i| {
                let phase = std::f64::consts::PI * (i as f64 + 0.5) / OVERLAP_FRAMES as f64;
                0.5 * (1.0 - phase.cos())
            })
            .collect();
        Self {
            target_ms: MIN_TARGET_MS,
            mode: RegulationMode::Normal,
            rebuffering: false,
            warm_resuming: false,
            prebuffer_since: None,
            prebuffer_last_growth: None,
            underruns: 0,
            wsola_expands: 0,
            wsola_compresses: 0,
            clean_frames: 0,
            since_last_bump_frames: PROACTIVE_BUMP_COOLDOWN_FRAMES,
            silent_tail_frames: SILENT_TAIL_FRAMES,
            fade_in_pos: FADE_IN_FRAMES,
            last_arrival: None,
            history: VecDeque::with_capacity(HISTORY_CAPACITY_FRAMES + 64),
            pending_splice: VecDeque::with_capacity(MAX_LAG_FRAMES + 64),
            splice_cooldown: 0,
            transient_defers: 0,
            tail_bridge_used: false,
            wsola_buf: Vec::with_capacity(HISTORY_CAPACITY_FRAMES),
            hann,
        }
    }
}

impl AdaptivePacer {
    /// Observe an incoming packet arrival timestamp so sudden Wi-Fi/Tailscale
    /// burst pauses proactively widen `target_ms` via pitch-preserving WSOLA
    /// expansion before the hardware ring runs dry.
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
        // Ignore genuine app silence pauses (>= 300 ms) and routine Wi-Fi
        // micro-jitter already well inside our current cushion; only raise
        // target proactively when a stall burst genuinely threatens the
        // current cushion (`gap_ms >= target_ms - 15`).
        let threat_floor = self.target_ms.saturating_sub(15);
        if (threat_floor..=280).contains(&gap_ms) {
            let desired = (gap_ms.saturating_add(30)).clamp(MIN_TARGET_MS, MAX_TARGET_MS);
            if desired >= self.target_ms.saturating_add(15) {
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

    pub fn wsola_expands(&self) -> u64 {
        self.wsola_expands
    }

    pub fn wsola_compresses(&self) -> u64 {
        self.wsola_compresses
    }

    pub fn needs_prebuffer(&self) -> bool {
        self.rebuffering || self.warm_resuming
    }

    #[cfg(test)]
    pub fn is_rebuffering(&self) -> bool {
        self.rebuffering
    }

    /// Frames currently staged inside the WSOLA splice buffer.
    pub fn pending_frames(&self) -> usize {
        self.pending_splice.len()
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
            self.warm_resuming = false;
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
            self.warm_resuming = false;
            self.prebuffer_since = None;
            self.prebuffer_last_growth = None;
            return Ok(());
        }
        let rem_quiet = quiet_limit.saturating_sub(quiet_for);
        let rem_total = total_limit.saturating_sub(total_elapsed);
        Err(Some(rem_quiet.min(rem_total)))
    }

    /// Called when the WASAPI render ring hits zero while `started == true` and
    /// `queue` + `pending_splice` are empty. Returns `true` if this was a
    /// genuine active-audio underrun (and enters brief rebuffering with
    /// fade-in), or `false` if the stream had already faded into trailing silence.
    pub fn on_empty_ring(&mut self) -> bool {
        if self.rebuffering {
            return false;
        }
        if self.silent_tail_frames >= SILENT_TAIL_FRAMES {
            if !self.warm_resuming {
                self.warm_resuming = true;
                self.prebuffer_since = None;
                self.prebuffer_last_growth = None;
                self.mode = RegulationMode::Normal;
                self.last_arrival = None;
                self.history.clear();
                self.pending_splice.clear();
                self.splice_cooldown = 0;
                self.transient_defers = 0;
                self.tail_bridge_used = false;
            }
            return false;
        }
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
        self.clean_frames = 0;
        self.since_last_bump_frames = 0;
        self.rebuffering = true;
        self.warm_resuming = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.fade_in_pos = 0;
        self.mode = RegulationMode::Normal;
        self.history.clear();
        self.pending_splice.clear();
        self.splice_cooldown = 0;
        self.transient_defers = 0;
        self.tail_bridge_used = false;
        true
    }

    /// Reset transient state when WASAPI stops after prolonged idle silence.
    pub fn on_idle_stop(&mut self) {
        self.target_ms = MIN_TARGET_MS;
        self.clean_frames = 0;
        self.rebuffering = false;
        self.warm_resuming = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.mode = RegulationMode::Normal;
        self.fade_in_pos = FADE_IN_FRAMES;
        self.silent_tail_frames = SILENT_TAIL_FRAMES;
        self.last_arrival = None;
        self.history.clear();
        self.pending_splice.clear();
        self.splice_cooldown = 0;
        self.transient_defers = 0;
        self.tail_bridge_used = false;
    }

    fn update_mode(&mut self, level_ms: u32) -> RegulationMode {
        self.mode = match self.mode {
            RegulationMode::Normal => {
                if level_ms < self.target_ms.saturating_sub(EXPAND_BELOW_MS)
                    || level_ms < LOW_WATER_MS
                {
                    RegulationMode::Expand
                } else if level_ms > self.target_ms.saturating_add(COMPRESS_ABOVE_MS) {
                    RegulationMode::Compress
                } else {
                    RegulationMode::Normal
                }
            }
            RegulationMode::Expand => {
                if level_ms >= self.target_ms {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Expand
                }
            }
            RegulationMode::Compress => {
                if level_ms <= self.target_ms.saturating_add(COMPRESS_EXIT_ABOVE_MS) {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Compress
                }
            }
        };
        self.mode
    }

    /// Pull up to `max_out_frames` stereo frames from `queue` (and any staged
    /// WSOLA splice buffer) into `out`, applying pitch-preserving WSOLA
    /// expansion/compression only when outside the hysteresis deadband.
    pub fn pull_into(
        &mut self,
        queue: &mut Queue,
        max_out_frames: usize,
        wasapi_padding_frames: u32,
        out: &mut Vec<u8>,
    ) -> usize {
        out.clear();
        if max_out_frames == 0 || (queue.frames() == 0 && self.pending_splice.is_empty()) {
            return 0;
        }
        let total_frames = wasapi_padding_frames
            .saturating_add(queue.frames() as u32)
            .saturating_add(self.pending_splice.len() as u32);
        let level_ms = total_frames / FRAMES_PER_MS;

        // Proactively widen the jitter cushion if active playback dips close to empty
        // so pitch-preserving WSOLA rebuilds headroom before an audible underrun occurs.
        if total_frames < LOW_WATER_MS * FRAMES_PER_MS
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.since_last_bump_frames >= PROACTIVE_BUMP_COOLDOWN_FRAMES
        {
            self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
            self.clean_frames = 0;
            self.since_last_bump_frames = 0;
        }

        let mode = self.update_mode(level_ms);
        let urgent_expand = level_ms < LOW_WATER_MS.saturating_add(10);
        let urgent_compress = level_ms > self.target_ms.saturating_add(URGENT_COMPRESS_ABOVE_MS);

        // Stage at most one WSOLA splice when outside deadband and cooldown elapsed.
        if self.pending_splice.is_empty() && self.splice_cooldown == 0 {
            match mode {
                RegulationMode::Expand => {
                    self.try_stage_expand(queue, urgent_expand);
                }
                RegulationMode::Compress => {
                    self.try_stage_compress(queue, urgent_compress);
                }
                RegulationMode::Normal => {
                    self.transient_defers = 0;
                }
            }
        }

        let fast_path = self.pending_splice.is_empty() && self.fade_in_pos >= FADE_IN_FRAMES;
        let mut produced = if fast_path {
            let frames = max_out_frames.min(queue.frames());
            out.resize(frames * FRAME_BYTES, 0);
            queue.fill(out);
            self.observe_bytes_and_history(out);
            if frames > 0 {
                self.tail_bridge_used = false;
            }
            self.splice_cooldown = self.splice_cooldown.saturating_sub(frames);
            frames
        } else {
            out.reserve(max_out_frames * FRAME_BYTES);
            let mut written = 0usize;
            while written < max_out_frames {
                let (frame, from_source) = if let Some(f) = self.pending_splice.pop_front() {
                    (f, false)
                } else if let Some(f) = queue.pop_frame() {
                    self.tail_bridge_used = false;
                    (f, true)
                } else {
                    break;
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
                self.push_history_frame(frame);
                self.observe_silence_frame(frame);
                out.extend_from_slice(&frame[0].to_le_bytes());
                out.extend_from_slice(&frame[1].to_le_bytes());
                written += 1;
                if from_source {
                    self.splice_cooldown = self.splice_cooldown.saturating_sub(1);
                }
            }
            written
        };

        // Only bridge if total hardware audio (`wasapi_padding + produced`) is
        // genuinely about to hit digital zero on this 10 ms quantum (< 10 ms
        // left). Always emit one FULL stereo pitch period (`best_lag` frames)
        // so both the start and the end of the bridge remain phase-locked with
        // the arriving stream (zero click, zero pitch shift).
        let hardware_after = wasapi_padding_frames as usize + produced;
        if produced < max_out_frames
            && hardware_after < FRAMES_PER_MS as usize * 10
            && queue.frames() == 0
            && self.pending_splice.is_empty()
            && !self.tail_bridge_used
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.try_stage_tail_bridge()
        {
            self.tail_bridge_used = true;
            while produced < max_out_frames {
                let Some(frame) = self.pending_splice.pop_front() else {
                    break;
                };
                self.push_history_frame(frame);
                self.observe_silence_frame(frame);
                out.extend_from_slice(&frame[0].to_le_bytes());
                out.extend_from_slice(&frame[1].to_le_bytes());
                produced += 1;
            }
        }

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

    /// Stage one pitch-preserving WSOLA expansion splice (`+L*` frames,
    /// `4.5..14.0 ms`) into `pending_splice` without consuming `queue`, so
    /// buffered depth rises by `L*` frames at exact `0 cents` pitch shift.
    fn try_stage_expand(&mut self, queue: &Queue, urgent: bool) {
        if queue.frames() < OVERLAP_FRAMES {
            return;
        }
        // Check if boundary is already quiet silence -> transparent zero-cost pad.
        if self.history.len() >= OVERLAP_FRAMES {
            let hist_start = self.history.len() - OVERLAP_FRAMES;
            let hist_quiet = (hist_start..self.history.len()).all(|i| {
                let f = self.history[i];
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            });
            let queue_quiet = (0..OVERLAP_FRAMES).all(|i| {
                queue.peek_frame(i).is_some_and(|f| {
                    f[0].unsigned_abs() <= QUIET_SPLICE_PEAK
                        && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
                })
            });
            if hist_quiet && queue_quiet {
                self.pending_splice
                    .extend(std::iter::repeat_n([0i16, 0i16], SILENCE_SPLICE_FRAMES));
                self.transient_defers = 0;
                self.splice_cooldown = 0;
                return;
            }
        }
        if self.history.len() < MAX_LAG_FRAMES {
            return;
        }
        // Build unified timeline: [history tail (MAX_LAG_FRAMES) | queue head (OVERLAP_FRAMES)].
        self.wsola_buf.clear();
        let skip = self.history.len() - MAX_LAG_FRAMES;
        self.wsola_buf
            .extend(self.history.iter().skip(skip).copied());
        queue.peek_frames_into(OVERLAP_FRAMES, &mut self.wsola_buf);
        if self.wsola_buf.len() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }

        let template = &self.wsola_buf[MAX_LAG_FRAMES..MAX_LAG_FRAMES + OVERLAP_FRAMES];
        let (best_lag, best_ncc) = find_best_expand_lag(&self.wsola_buf, template);
        if best_ncc < TRANSIENT_NCC_FLOOR && !urgent && self.transient_defers < MAX_TRANSIENT_DEFERS
        {
            self.transient_defers += 1;
            self.splice_cooldown = FRAMES_PER_MS as usize * 8;
            return;
        }
        self.transient_defers = 0;

        // Synthesize `best_lag` extra frames:
        // - [0..OVERLAP_FRAMES]: Hann crossfade from `template` (seamless after
        //   history.back()) into `wsola_buf[MAX_LAG - best_lag .. +OVERLAP]`.
        // - [OVERLAP_FRAMES..best_lag]: direct copy through `wsola_buf[MAX_LAG - 1]`,
        //   ending on the exact predecessor of `queue[0]`.
        let src_start = MAX_LAG_FRAMES - best_lag;
        for i in 0..OVERLAP_FRAMES {
            let w = self.hann[i];
            let a = self.wsola_buf[MAX_LAG_FRAMES + i];
            let b = self.wsola_buf[src_start + i];
            self.pending_splice.push_back(crossfade(a, b, w));
        }
        for i in OVERLAP_FRAMES..best_lag {
            self.pending_splice.push_back(self.wsola_buf[src_start + i]);
        }
        self.wsola_expands = self.wsola_expands.saturating_add(1);
        self.splice_cooldown = if urgent {
            URGENT_SPLICE_COOLDOWN_FRAMES
        } else {
            SPLICE_COOLDOWN_FRAMES
        };
    }

    /// Stage one pitch-preserving WSOLA compression splice (`-L*` frames,
    /// `4.5..14.0 ms`) from `queue` into `pending_splice`, draining excess
    /// latency at exact `0 cents` pitch shift.
    fn try_stage_compress(&mut self, queue: &mut Queue, urgent: bool) {
        if queue.frames() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }
        self.wsola_buf.clear();
        queue.peek_frames_into(MAX_LAG_FRAMES + OVERLAP_FRAMES, &mut self.wsola_buf);
        if self.wsola_buf.len() < MAX_LAG_FRAMES + OVERLAP_FRAMES {
            return;
        }

        // Fast-path silence drop.
        let head_quiet = self.wsola_buf[..SILENCE_SPLICE_FRAMES + OVERLAP_FRAMES]
            .iter()
            .all(|f| {
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            });
        if head_quiet {
            queue.discard_frames(SILENCE_SPLICE_FRAMES);
            self.transient_defers = 0;
            self.splice_cooldown = 0;
            return;
        }

        let template = &self.wsola_buf[..OVERLAP_FRAMES];
        let (best_lag, best_ncc) = find_best_compress_lag(&self.wsola_buf, template);
        if best_ncc < TRANSIENT_NCC_FLOOR && !urgent && self.transient_defers < MAX_TRANSIENT_DEFERS
        {
            self.transient_defers += 1;
            self.splice_cooldown = FRAMES_PER_MS as usize * 8;
            return;
        }
        self.transient_defers = 0;

        // Crossfade [0..OVERLAP_FRAMES] into [best_lag..best_lag + OVERLAP_FRAMES],
        // advancing queue by `best_lag + OVERLAP_FRAMES` while emitting `OVERLAP_FRAMES`.
        for i in 0..OVERLAP_FRAMES {
            let w = self.hann[i];
            let a = self.wsola_buf[i];
            let b = self.wsola_buf[best_lag + i];
            self.pending_splice.push_back(crossfade(a, b, w));
        }
        queue.discard_frames(best_lag + OVERLAP_FRAMES);
        self.wsola_compresses = self.wsola_compresses.saturating_add(1);
        self.splice_cooldown = if urgent {
            URGENT_SPLICE_COOLDOWN_FRAMES
        } else {
            SPLICE_COOLDOWN_FRAMES
        };
    }

    /// Emergency one-shot full-period pitch extrapolation from `self.history`
    /// when hardware audio is genuinely about to underrun (< 10 ms remaining).
    /// Staging the complete `best_lag` pitch cycle keeps BOTH the leading edge
    /// and trailing edge phase-locked to `history.back()`, eliminating hard
    /// zero-fill clicks and phase jumps when the delayed packet arrives.
    fn try_stage_tail_bridge(&mut self) -> bool {
        if self.history.len() < HISTORY_CAPACITY_FRAMES {
            return false;
        }
        self.wsola_buf.clear();
        let skip = self.history.len() - HISTORY_CAPACITY_FRAMES;
        self.wsola_buf
            .extend(self.history.iter().skip(skip).copied());
        let tail_start = HISTORY_CAPACITY_FRAMES - OVERLAP_FRAMES;
        let template = &self.wsola_buf[tail_start..HISTORY_CAPACITY_FRAMES];
        let quiet = template.iter().all(|f| {
            f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
        });
        if quiet {
            return false;
        }
        let mut best_lag = MIN_LAG_FRAMES;
        let mut best_ncc = f64::NEG_INFINITY;
        let mut lag = MIN_LAG_FRAMES;
        while lag <= MAX_LAG_FRAMES {
            let start = tail_start - lag;
            let ncc = stereo_ncc(
                template,
                &self.wsola_buf[start..start + OVERLAP_FRAMES],
                COARSE_STEP,
            );
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = lag;
            }
            lag += COARSE_STEP;
        }
        let lo = best_lag.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
        let hi = (best_lag + COARSE_STEP).min(MAX_LAG_FRAMES);
        best_ncc = f64::NEG_INFINITY;
        for cand in lo..=hi {
            let start = tail_start - cand;
            let ncc = stereo_ncc(template, &self.wsola_buf[start..start + OVERLAP_FRAMES], 1);
            if ncc > best_ncc {
                best_ncc = ncc;
                best_lag = cand;
            }
        }
        // Copy one COMPLETE pitch cycle `wsola_buf[HISTORY_CAPACITY - best_lag .. HISTORY_CAPACITY]`
        // so both ends are phase-matched to `history.back()`.
        let cont_start = HISTORY_CAPACITY_FRAMES - best_lag;
        for i in 0..best_lag {
            self.pending_splice
                .push_back(self.wsola_buf[cont_start + i]);
        }
        true
    }

    fn push_history_frame(&mut self, frame: [i16; 2]) {
        if self.history.len() == HISTORY_CAPACITY_FRAMES {
            self.history.pop_front();
        }
        self.history.push_back(frame);
    }

    fn observe_silence_frame(&mut self, frame: [i16; 2]) {
        if frame[0].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
            && frame[1].unsigned_abs() <= SILENCE_PEAK_THRESHOLD
        {
            self.silent_tail_frames = self
                .silent_tail_frames
                .saturating_add(1)
                .min(SILENT_TAIL_FRAMES);
        } else {
            self.silent_tail_frames = 0;
        }
    }

    fn observe_bytes_and_history(&mut self, bytes: &[u8]) {
        for chunk in bytes.as_chunks::<4>().0 {
            let frame = [
                i16::from_le_bytes([chunk[0], chunk[1]]),
                i16::from_le_bytes([chunk[2], chunk[3]]),
            ];
            self.push_history_frame(frame);
            self.observe_silence_frame(frame);
        }
    }
}

fn crossfade(a: [i16; 2], b: [i16; 2], weight_b: f64) -> [i16; 2] {
    let wa = 1.0 - weight_b;
    [
        (f64::from(a[0]) * wa + f64::from(b[0]) * weight_b)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
        (f64::from(a[1]) * wa + f64::from(b[1]) * weight_b)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
    ]
}

fn stereo_ncc(template: &[[i16; 2]], candidate: &[[i16; 2]], stride: usize) -> f64 {
    let mut dot = 0.0f64;
    let mut et = 0.0f64;
    let mut ec = 0.0f64;
    let mut i = 0usize;
    while i < template.len() {
        let tl = f64::from(template[i][0]);
        let tr = f64::from(template[i][1]);
        let cl = f64::from(candidate[i][0]);
        let cr = f64::from(candidate[i][1]);
        dot += tl * cl + tr * cr;
        et += tl * tl + tr * tr;
        ec += cl * cl + cr * cr;
        i += stride;
    }
    let denom = (et * ec).sqrt();
    if denom <= 1e-6 { 0.0 } else { dot / denom }
}

fn find_best_expand_lag(buf: &[[i16; 2]], template: &[[i16; 2]]) -> (usize, f64) {
    let mut best_coarse = MIN_LAG_FRAMES;
    let mut best_score = f64::NEG_INFINITY;
    let mut lag = MIN_LAG_FRAMES;
    while lag <= MAX_LAG_FRAMES {
        let start = MAX_LAG_FRAMES - lag;
        let score = stereo_ncc(template, &buf[start..start + OVERLAP_FRAMES], 2);
        if score > best_score {
            best_score = score;
            best_coarse = lag;
        }
        lag += COARSE_STEP;
    }
    let lo = best_coarse.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
    let hi = (best_coarse + COARSE_STEP).min(MAX_LAG_FRAMES);
    let mut best_lag = best_coarse;
    let mut exact_score = f64::NEG_INFINITY;
    for candidate_lag in lo..=hi {
        let start = MAX_LAG_FRAMES - candidate_lag;
        let score = stereo_ncc(template, &buf[start..start + OVERLAP_FRAMES], 1);
        if score > exact_score {
            exact_score = score;
            best_lag = candidate_lag;
        }
    }
    (best_lag, exact_score)
}

fn find_best_compress_lag(buf: &[[i16; 2]], template: &[[i16; 2]]) -> (usize, f64) {
    let mut best_coarse = MIN_LAG_FRAMES;
    let mut best_score = f64::NEG_INFINITY;
    let mut lag = MIN_LAG_FRAMES;
    while lag <= MAX_LAG_FRAMES {
        let score = stereo_ncc(template, &buf[lag..lag + OVERLAP_FRAMES], 2);
        if score > best_score {
            best_score = score;
            best_coarse = lag;
        }
        lag += COARSE_STEP;
    }
    let lo = best_coarse.saturating_sub(COARSE_STEP).max(MIN_LAG_FRAMES);
    let hi = (best_coarse + COARSE_STEP).min(MAX_LAG_FRAMES);
    let mut best_lag = best_coarse;
    let mut exact_score = f64::NEG_INFINITY;
    for candidate_lag in lo..=hi {
        let score = stereo_ncc(
            template,
            &buf[candidate_lag..candidate_lag + OVERLAP_FRAMES],
            1,
        );
        if score > exact_score {
            exact_score = score;
            best_lag = candidate_lag;
        }
    }
    (best_lag, exact_score)
}

/// Deterministic headless model of the production WASAPI render loop
/// (`Queue` + `AdaptivePacer` + 40 ms hardware ring) for automated network
/// benchmarks and audio-glitch regression testing.
pub struct SoftwareSink {
    queue: Queue,
    pacer: AdaptivePacer,
    ring_capacity: u32,
    target_padding: u32,
    ring_pcm: VecDeque<u8>,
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
            ring_pcm: VecDeque::with_capacity(ring_capacity as usize * FRAME_BYTES),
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
        let queued = self
            .queue
            .frames()
            .saturating_add(self.pacer.pending_frames());

        if self.started && padding == 0 && queued == 0 {
            let _ = self.pacer.on_empty_ring();
        }

        let ready_to_pull = (self.started && !self.pacer.needs_prebuffer())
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
            let produced = self.pacer.pull_into(
                &mut self.queue,
                desired_fill as usize,
                padding,
                &mut self.scratch,
            );
            if produced > 0 {
                self.ring_pcm.extend(&self.scratch);
                self.rendered_frames = self.rendered_frames.saturating_add(produced as u64);
                self.started = true;
            }
        }

        let buffered_after = ((self.ring_pcm.len() / FRAME_BYTES) as u32)
            .saturating_add(self.queue.frames() as u32)
            .saturating_add(self.pacer.pending_frames() as u32);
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

    /// Total active-audio underruns recorded by `AdaptivePacer`.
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

    fn dual_tone_bytes(start: usize, frames: usize, amplitude: i16) -> Vec<u8> {
        (start..start + frames)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let l = ((t * 440.0 * std::f64::consts::TAU).sin() * f64::from(amplitude)).round()
                    as i16;
                let r = ((t * 660.0 * std::f64::consts::TAU).sin() * f64::from(amplitude)).round()
                    as i16;
                [l, r].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect()
    }

    /// Estimate max pitch error in cents over 100 ms sliding windows on a 440 Hz channel.
    fn max_pitch_error_cents_440(interleaved_stereo: &[i16]) -> f64 {
        let left: Vec<i16> = interleaved_stereo.iter().step_by(2).copied().collect();
        let win = 4_800usize; // 100 ms
        let hop = 2_400usize; // 50 ms
        let mut max_cents = 0.0f64;
        let mut start = 0usize;
        while start + win <= left.len() {
            let slice = &left[start..start + win];
            let mut crossings = Vec::new();
            for i in 1..slice.len() {
                let a = f64::from(slice[i - 1]);
                let b = f64::from(slice[i]);
                if a <= 0.0 && b > 0.0 {
                    let frac = -a / (b - a);
                    crossings.push((i - 1) as f64 + frac);
                }
            }
            if crossings.len() >= 10 {
                let span = crossings[crossings.len() - 1] - crossings[0];
                let cycles = (crossings.len() - 1) as f64;
                let est_hz = cycles * 48_000.0 / span;
                let cents = (1200.0 * (est_hz / 440.0).log2()).abs();
                if cents > max_cents {
                    max_cents = cents;
                }
            }
            start += hop;
        }
        max_cents
    }

    #[test]
    fn deadband_passes_through_bit_exact_and_wsola_preserves_pitch_during_expand_and_compress() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let pcm = dual_tone_bytes(0, 480 * 4, 12_000);
        queue.push(&pcm).unwrap();

        // Total buffered = 45 ms padding + 40 ms queue = 85 ms (inside deadband).
        let mut out = Vec::new();
        let n = pacer.pull_into(&mut queue, 480, 48 * 45, &mut out);
        assert_eq!(n, 480);
        assert_eq!(out, &pcm[..480 * FRAME_BYTES]);

        // Feed a 2-second continuous 440/660 Hz tone while forcing WSOLA expansion
        // (simulating buffer refill from 40 ms -> 85 ms) and then compression
        // (simulating draining 160 ms -> 100 ms). Pitch must stay locked within 3 cents
        // with zero audible waveform clicks!
        let mut pacer = AdaptivePacer::default();
        let mut q = Queue::default();
        let mut rendered_i16 = Vec::new();
        let mut pos = 0usize;
        let mut total_consumed = 0usize;
        let mut total_produced_expand = 0usize;

        // Warm history with 20 ms bit-exact.
        q.push(&dual_tone_bytes(pos, 960, 12_000)).unwrap();
        pos += 960;
        pacer.pull_into(&mut q, 960, 48 * 85, &mut out);
        for c in out.as_chunks::<2>().0 {
            rendered_i16.push(i16::from_le_bytes(*c));
        }

        // Expand phase: 600 ms of output while reported padding stays low (30 ms).
        for _ in 0..60 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            let before = q.frames();
            let produced = pacer.pull_into(&mut q, 480, 48 * 20, &mut out);
            total_consumed += before - q.frames();
            total_produced_expand += produced;
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            total_produced_expand > total_consumed + 48 * 25,
            "WSOLA expand must insert >= 25 ms cushion (produced={total_produced_expand}, consumed={total_consumed})"
        );

        // Compress phase: 600 ms of output while reported padding is high (155 ms).
        let mut compress_consumed = 0usize;
        let mut compress_produced = 0usize;
        for _ in 0..60 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            let before = q.frames();
            let produced = pacer.pull_into(&mut q, 480, 48 * 155, &mut out);
            compress_consumed += before - q.frames();
            compress_produced += produced;
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            compress_consumed > compress_produced + 48 * 25,
            "WSOLA compress must drain >= 25 ms excess (consumed={compress_consumed}, produced={compress_produced})"
        );

        let max_cents = max_pitch_error_cents_440(&rendered_i16);
        assert!(
            max_cents <= 3.0,
            "WSOLA must preserve musical pitch within 3 cents (measured {max_cents:.2} cents)"
        );

        // Verify zero clicks/pops (adjacent delta stays far below click threshold).
        let mut max_delta = 0i32;
        for frame in 1..(rendered_i16.len() / 2) {
            let dl = (i32::from(rendered_i16[frame * 2])
                - i32::from(rendered_i16[(frame - 1) * 2]))
            .abs();
            let dr = (i32::from(rendered_i16[frame * 2 + 1])
                - i32::from(rendered_i16[(frame - 1) * 2 + 1]))
            .abs();
            max_delta = max_delta.max(dl).max(dr);
        }
        assert!(
            max_delta < 1_600,
            "WSOLA splice must remain click-free (max adjacent delta={max_delta})"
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
        queue.push(&dual_tone_bytes(0, 480 * 2, 12_000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 1);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS + TARGET_STEP_UP_MS);
        assert!(pacer.is_rebuffering());

        // Rebuffering resumes promptly once 35 ms is queued while WSOLA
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
        // A 20 ms UI click sits below 40 ms cold-start prebuffer, then flushes after 30 ms quiet.
        assert!(pacer.check_prebuffer(48 * 20, 48 * 320, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(15))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 320, t0 + Duration::from_millis(35))
                .is_ok()
        );
    }

    #[test]
    fn sustained_clean_playback_decays_target_back_down() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        queue.push(&dual_tone_bytes(0, 480 * 2, 8_000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.target_ms(), 115);
        pacer.rebuffering = false;

        // 30 seconds of clean 10 ms pulls decays target from 115 ms -> 105 ms.
        let chunk = dual_tone_bytes(0, 480, 8_000);
        for _ in 0..3_000 {
            queue.push(&chunk).unwrap();
            pacer.pull_into(&mut queue, 480, 48 * 105, &mut out);
        }
        assert_eq!(pacer.target_ms(), 105);
    }

    #[test]
    fn warm_standby_silence_drain_rebuilds_prebuffer_without_underrun_or_target_bump() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();

        // Drain 120 ms of trailing silence, then hit empty hardware ring.
        queue.push(&vec![0u8; 480 * 12 * FRAME_BYTES]).unwrap();
        pacer.pull_into(&mut queue, 480 * 12, 48 * 40, &mut out);
        assert!(!pacer.on_empty_ring());
        assert_eq!(pacer.underruns(), 0);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);
        assert!(
            pacer.needs_prebuffer(),
            "post-silence warm standby must re-enter prebuffer instead of draining bare 10 ms packets"
        );

        // First 10..30 ms of the resumed track accumulates before playback pulls.
        let t0 = Instant::now();
        assert!(pacer.check_prebuffer(48 * 10, 48 * 320, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 30, 48 * 320, t0 + Duration::from_millis(20))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 40, 48 * 320, t0 + Duration::from_millis(30))
                .is_ok()
        );
        assert!(!pacer.needs_prebuffer());
        assert_eq!(pacer.underruns(), 0);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);
    }

    #[test]
    fn routine_wifi_jitter_inside_cushion_does_not_bump_target_or_trigger_wsola() {
        let mut pacer = AdaptivePacer::default();
        // Routine 40..65 ms arrival jitter fits comfortably inside the 85 ms
        // cushion and must not raise target_ms or induce WSOLA splices.
        pacer.observe_gap_ms(40);
        pacer.observe_gap_ms(55);
        pacer.observe_gap_ms(65);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);

        // A genuine cushion-threatening stall burst (> target - 15 ms) raises target.
        pacer.observe_gap_ms(90);
        assert_eq!(pacer.target_ms(), 120);
        // Sustained app pause (>= 300 ms) is ignored.
        pacer.observe_gap_ms(500);
        assert_eq!(pacer.target_ms(), 120);
    }
}
