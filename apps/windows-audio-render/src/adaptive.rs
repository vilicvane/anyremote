//! Envelope-separated adaptive jitter cushion, silence-first adjustment,
//! continuous 4-point Catmull-Rom cubic micro-resampling, and click-free
//! underrun recovery for 48 kHz stereo PCM16 playback.
//!
//! Keeps WASAPI's hardware buffer at 80 ms (immune to 35–65 ms client GPU/DPC
//! scheduling spikes) while dynamically managing total playback cushion
//! (`wasapi_padding + queue_frames`) between 120 ms (clean LAN / healthy Wi-Fi,
//! lip-sync friendly) and 400 ms (heavy Wi-Fi off-channel scan / Tailscale
//! burst spells) via a valley-immune Peaks-Over-Threshold (POT) tail estimator
//! targeting `P(underrun within 1 minute) <= 3%` without fixed heuristic margins.
//!
//! Key invariant: regulation decisions are driven by the sliding 800 ms **upper
//! envelope** (`window_max_ms`, the post-burst base cushion) rather than
//! instantaneous `level_ms`, so transient zero-loss Wi-Fi packet-clumping
//! troughs (`30..150 ms`) ride through on the 100% bit-exact `memcpy` fast path
//! with zero expand/compress oscillation. When true base cushion must expand or
//! compress (after target step-up or long-term clock drift), quiet spans are
//! padded/trimmed at 0 cents first, and active polyphonic music uses a smooth
//! C1-continuous 4-point cubic fractional resampler capped at `<= 3.5 cents`
//! (`±0.18..0.20%`) with zero waveform splices, drum flamming, or clicks.

use crate::queue::{FRAME_BYTES, Queue};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(super) const FRAMES_PER_MS: u32 = 48;
/// Default steady-state total cushion (WASAPI padding + queue). 120 ms absorbs
/// routine 30–105 ms Wi-Fi PSM / off-channel scan bursts bit-exactly on the
/// very first spike while staying comfortably inside lip-sync tolerance.
pub(super) const MIN_TARGET_MS: u32 = 120;
/// Adaptive ceiling under heavy Wi-Fi off-channel scan / Tailscale jitter bursts.
/// Allows clearing `300..365 ms` radio scan storms so 1-minute glitch probability
/// stays `<= 3%` on bursty Wi-Fi while clean links remain pinned at `MIN_TARGET_MS`.
pub(super) const MAX_TARGET_MS: u32 = 400;
const TARGET_STEP_UP_MS: u32 = 30;
const TARGET_STEP_DOWN_MS: u32 = 10;
const TARGET_FAST_STEP_DOWN_MS: u32 = 20;
/// 30 seconds of clean rendered audio with safe burst troughs before stepping
/// `target_ms` back down toward the statistical floor.
const DECAY_CLEAN_FRAMES: u64 = 48_000 * 30;
/// Never decay `target_ms` down while worst-case burst troughs dipped below
/// 50 ms during the decay window.
const DECAY_SAFE_FLOOR_MS: u32 = 50;
/// 3 seconds cooldown between proactive low-water target bumps.
const PROACTIVE_BUMP_COOLDOWN_FRAMES: u64 = 48_000 * 3;
/// Low-water mark that triggers a proactive cushion increase before underrun.
const LOW_WATER_MS: u32 = 25;

/// Quantile-budgeted jitter estimator constants:
/// - Target 1-minute underrun probability `P_1MIN_TARGET = 3%` maps via
///   Extreme Value Theory over 1-second block maxima (`48_000` rendered frames)
///   to per-second exceedance `p_sec = -ln(1 - 0.03) / 60 ~= 0.00050766`.
/// - Exponentially weighted 1-second block-maxima histogram (`128 x 5 ms`
///   centroid bins up to 640 ms) with 60 s half-life retains recurring 2–3 min
///   Wi-Fi scan patterns while allowing isolated shocks to age out cleanly.
const JITTER_EPOCH_FRAMES: u32 = 48_000;
const JITTER_HIST_BINS: usize = 128;
const JITTER_BIN_WIDTH_MS: u32 = 5;
const JITTER_HALF_LIFE_S: f64 = 60.0;
const JITTER_P_1MIN_TARGET: f64 = 0.03;
const JITTER_POT_MIN_WEIGHT: f64 = 40.0;
const JITTER_POT_MIN_TAIL_WEIGHT: f64 = 4.0;
const JITTER_DENORMAL_FLOOR: f64 = 1e-9;

/// Envelope-based hysteresis band around `target_ms`: normal Wi-Fi arrival
/// bursts leave `window_max_ms` pinned at `base_cushion` inside this deadband
/// so steady playback remains 100% bit-exact (`1.0x`).
const EXPAND_BELOW_MS: u32 = 15;
const COMPRESS_ABOVE_MS: u32 = 30;
const COMPRESS_EXIT_ABOVE_MS: u32 = 10;
const COMPRESS_SAFE_MIN_MS: u32 = 45;

/// Sliding 800 ms envelope window (`8 x 100 ms` buckets) separating true
/// post-burst base cushion (`max_ms`) from in-flight burst troughs (`min_ms`).
const ENVELOPE_BUCKETS: usize = 8;
const ENVELOPE_BUCKET_FRAMES: u32 = FRAMES_PER_MS * 100;
const ENVELOPE_MIN_OBSERVED_FRAMES: u32 = FRAMES_PER_MS * 300;

/// Continuous 4-point Catmull-Rom cubic micro-resampler ratios:
/// - Expand (`0.9980`): `-0.20%` (`-3.46 cents`, `+2.0 ms/s` cushion growth).
/// - Compress (`1.0018`): `+0.18%` (`+3.12 cents`, `-1.8 ms/s` excess drain).
///
/// Both stay strictly below the `4.0 cents` pitch-accuracy gate and human
/// musical pitch JND (`~5-10 cents`) with zero splice artifacts.
const EXPAND_STEP: f64 = 0.9980;
const COMPRESS_STEP: f64 = 1.0018;
/// Gentle `±0.05%` (`±0.86 cents`) phase alignment walk to return `phase -> 0.0`
/// seamlessly before snapping back into the bit-exact `memcpy` fast path.
const PHASE_ALIGN_STEP_DELTA: f64 = 0.0005;
/// Smooth rate slew (`~8 ms` ramp between `1.0` and `0.9980`/`1.0018`).
const STEP_SLEW_PER_FRAME: f64 = 0.000005;
const PHASE_SNAP_EPS: f64 = 0.001;

/// Silence-first transparent adjustment (0 cents, zero artifacts).
const QUIET_SPLICE_PEAK: u16 = 24;
const QUIET_BOUNDARY_FRAMES: usize = FRAMES_PER_MS as usize * 4;
const SILENCE_PAD_FRAMES: usize = FRAMES_PER_MS as usize * 8;

/// 2 ms linear ramp on underrun resume fade-in to eliminate clicks.
const FADE_FRAMES: u32 = FRAMES_PER_MS * 2;
/// Matches host `SilenceGate::SILENCE_PEAK_THRESHOLD` (~-78 dBFS).
const SILENCE_PEAK_THRESHOLD: u16 = 4;
/// 100 ms of trailing silence distinguishes legitimate pause/stop from real underrun.
const SILENT_TAIL_FRAMES: u32 = FRAMES_PER_MS * 100;
/// Cap on cold-start / warm-resume pre-roll so startup stays crisp while
/// starting directly at working `target_ms` (avoiding intro stretching).
const MAX_START_PREBUFFER_MS: u32 = 180;
/// Flush a short UI burst (e.g. a 20 ms notification sound) once no new audio
/// has entered the cold-start / warm-resume prebuffer for 120 ms — long enough
/// to ride through routine 35–95 ms Wi-Fi bursts without cutting prebuffer
/// short on music startup or track switches.
const COLD_START_QUIET_FLUSH_MS: u64 = 120;
/// During active-audio underrun recovery (`rebuffering`), never abort early on
/// transient Wi-Fi pauses; only flush if the stream genuinely stopped (250 ms).
const REBUFFER_QUIET_FLUSH_MS: u64 = 250;
const PREBUFFER_EXTRA_WAIT_MS: u64 = 120;

/// If a multi-second link stall dumps a huge queued burst into `Queue`,
/// crossfade-trim excess backlog back toward `target_ms + 30 ms` so lip-sync
/// recovers immediately instead of lagging 0.5 s for minutes.
const BACKLOG_TRIM_ABOVE_MS: u32 = 120;
const BACKLOG_TRIM_GOAL_ABOVE_MS: u32 = 30;
const BACKLOG_TRIM_MIN_DROP_FRAMES: usize = FRAMES_PER_MS as usize * 30;
const CROSSFADE_FRAMES: usize = FRAMES_PER_MS as usize * 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegulationMode {
    Normal,
    Expand,
    Compress,
}

#[derive(Clone, Copy, Debug)]
struct EnvelopeBucket {
    min_frames: u32,
    max_frames: u32,
    frames: u32,
    populated: bool,
}

impl Default for EnvelopeBucket {
    fn default() -> Self {
        Self {
            min_frames: u32::MAX,
            max_frames: 0,
            frames: 0,
            populated: false,
        }
    }
}

struct EnvelopeWindow {
    buckets: [EnvelopeBucket; ENVELOPE_BUCKETS],
    head: usize,
}

impl Default for EnvelopeWindow {
    fn default() -> Self {
        Self {
            buckets: [EnvelopeBucket::default(); ENVELOPE_BUCKETS],
            head: 0,
        }
    }
}

impl EnvelopeWindow {
    fn reset(&mut self) {
        self.buckets = [EnvelopeBucket::default(); ENVELOPE_BUCKETS];
        self.head = 0;
    }

    fn observe(&mut self, total_frames: u32, produced_frames: u32) {
        let bucket = &mut self.buckets[self.head];
        bucket.min_frames = bucket.min_frames.min(total_frames);
        bucket.max_frames = bucket.max_frames.max(total_frames);
        bucket.frames = bucket.frames.saturating_add(produced_frames);
        bucket.populated = true;
        if bucket.frames >= ENVELOPE_BUCKET_FRAMES {
            self.head = (self.head + 1) % ENVELOPE_BUCKETS;
            self.buckets[self.head] = EnvelopeBucket::default();
        }
    }

    fn observe_level(&mut self, total_frames: u32) {
        let bucket = &mut self.buckets[self.head];
        bucket.min_frames = bucket.min_frames.min(total_frames);
        bucket.max_frames = bucket.max_frames.max(total_frames);
        bucket.populated = true;
    }

    fn shift_delta(&mut self, delta_frames: i32) {
        if delta_frames == 0 {
            return;
        }
        for bucket in &mut self.buckets {
            if bucket.populated {
                bucket.min_frames = bucket.min_frames.saturating_add_signed(delta_frames);
                bucket.max_frames = bucket.max_frames.saturating_add_signed(delta_frames);
            }
        }
    }

    fn max_ms(&self) -> Option<u32> {
        self.buckets
            .iter()
            .filter(|b| b.populated)
            .map(|b| b.max_frames)
            .max()
            .map(|f| f / FRAMES_PER_MS)
    }

    fn min_ms(&self) -> Option<u32> {
        self.buckets
            .iter()
            .filter(|b| b.populated)
            .map(|b| b.min_frames)
            .min()
            .map(|f| f / FRAMES_PER_MS)
    }

    fn observed_frames(&self) -> u32 {
        self.buckets
            .iter()
            .filter(|b| b.populated)
            .map(|b| b.frames)
            .fold(0u32, u32::saturating_add)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct HistBin {
    weight: f64,
    sum_ms: f64,
}

impl HistBin {
    const ZERO: Self = Self {
        weight: 0.0,
        sum_ms: 0.0,
    };

    fn centroid(&self) -> f64 {
        if self.weight > 0.0 {
            self.sum_ms / self.weight
        } else {
            0.0
        }
    }
}

/// Exponentially weighted 1-second block-maxima arrival-gap estimator.
///
/// Combines the direct empirical survival quantile `Q_emp(1 - p_sec)` with a
/// valley-immune two-point Peaks-Over-Threshold (POT) exponential tail fit so:
/// - True heavy exponential tails (e.g. Wi-Fi jitter) proactively extrapolate
///   to the `P(underrun in 1 min) <= 3%` quantile with zero fixed headroom;
/// - Bimodal rare scans stay floored by `Q_emp(1 - p_sec)` without dilution;
/// - Bounded periodic bursts or decaying isolated shocks yield `beta == 0`
///   with zero bimodal over-inflation.
struct JitterEstimator {
    bins: [HistBin; JITTER_HIST_BINS],
    w_total: f64,
    current_sec_peak_ms: u32,
    saw_arrival_in_sec: bool,
    sec_frames: u32,
}

impl Default for JitterEstimator {
    fn default() -> Self {
        Self {
            bins: [HistBin::ZERO; JITTER_HIST_BINS],
            w_total: 0.0,
            current_sec_peak_ms: 0,
            saw_arrival_in_sec: false,
            sec_frames: 0,
        }
    }
}

impl JitterEstimator {
    fn decay_factor() -> f64 {
        0.5_f64.powf(1.0 / JITTER_HALF_LIFE_S)
    }

    fn p_sec_target() -> f64 {
        1.0 - (1.0 - JITTER_P_1MIN_TARGET).powf(1.0 / 60.0)
    }

    fn reset(&mut self) {
        *self = Self::default();
    }

    fn observe_gap_ms(&mut self, gap_ms: u32) {
        if (1..=1_000).contains(&gap_ms) {
            self.current_sec_peak_ms = self.current_sec_peak_ms.max(gap_ms);
            self.saw_arrival_in_sec = true;
        }
    }

    /// Advance rendered playback clock; commits one 1-second block maximum into
    /// the decaying histogram whenever `48_000` active frames elapsed with at
    /// least one observed continuous-stream arrival. Returns `true` when an
    /// epoch committed.
    fn advance_frames(&mut self, produced_frames: u32) -> bool {
        self.sec_frames = self.sec_frames.saturating_add(produced_frames);
        if self.sec_frames < JITTER_EPOCH_FRAMES {
            return false;
        }
        self.sec_frames %= JITTER_EPOCH_FRAMES;
        if !self.saw_arrival_in_sec {
            return false;
        }
        let peak_ms = self.current_sec_peak_ms;
        self.current_sec_peak_ms = 0;
        self.saw_arrival_in_sec = false;
        self.commit_second_peak(peak_ms);
        true
    }

    fn commit_second_peak(&mut self, peak_ms: u32) {
        let decay = Self::decay_factor();
        let mut total = 0.0;
        for bin in &mut self.bins {
            if bin.weight > 0.0 {
                let w = bin.weight * decay;
                if w < JITTER_DENORMAL_FLOOR {
                    *bin = HistBin::ZERO;
                } else {
                    bin.weight = w;
                    bin.sum_ms *= decay;
                    total += w;
                }
            }
        }
        let idx = (peak_ms / JITTER_BIN_WIDTH_MS).min((JITTER_HIST_BINS - 1) as u32) as usize;
        self.bins[idx].weight += 1.0;
        self.bins[idx].sum_ms += f64::from(peak_ms);
        self.w_total = total + 1.0;
    }

    /// Empirical upper quantile `Q_emp(1 - p_exceed)` from populated centroids.
    fn upper_quantile_ms(&self, p_exceed: f64) -> f64 {
        if self.w_total <= 0.0 {
            return 0.0;
        }
        let target_tail = (p_exceed * self.w_total).max(0.0);
        let mut acc = 0.0;
        let mut lowest = 0.0;
        for bin in self.bins.iter().rev() {
            if bin.weight > 0.0 {
                let c = bin.centroid();
                lowest = c;
                acc += bin.weight;
                if acc >= target_tail {
                    return c;
                }
            }
        }
        lowest
    }

    /// Valley-immune two-point POT tail estimate for exceedance probability
    /// `p_sec` anchored at threshold exceedance `p_u`.
    fn pot_estimate_ms(&self, p_u: f64, p_sec: f64) -> f64 {
        let p_hi = p_u * 0.5;
        let u_lo = self.upper_quantile_ms(p_u);
        let u_hi = self.upper_quantile_ms(p_hi);
        let beta_1 = ((u_hi - u_lo) / std::f64::consts::LN_2).max(0.0);
        let tail_w = p_hi * self.w_total;
        let mut excess_sum = 0.0;
        for bin in self.bins.iter().rev() {
            if bin.weight > 0.0 {
                let c = bin.centroid();
                if c > u_hi {
                    excess_sum += (c - u_hi) * bin.weight;
                } else {
                    break;
                }
            }
        }
        let beta_2 = if tail_w > 0.0 {
            (excess_sum / tail_w).max(0.0)
        } else {
            0.0
        };
        let beta = beta_1.min(beta_2);
        if beta <= 0.0 || p_sec >= p_hi {
            u_hi
        } else {
            u_hi + beta * (p_hi / p_sec).ln()
        }
    }

    /// Estimated 1-second peak gap quantile `Q_{1 - p_sec}` in milliseconds.
    fn estimated_peak_ms(&self) -> f64 {
        if self.w_total <= 0.0 {
            return 0.0;
        }
        let p_sec = Self::p_sec_target();
        let q_emp = self.upper_quantile_ms(p_sec);
        if self.w_total < JITTER_POT_MIN_WEIGHT {
            return q_emp;
        }
        let mut pot_min: Option<f64> = None;
        for p_u in [0.10_f64, 0.05_f64] {
            if p_u * self.w_total >= JITTER_POT_MIN_TAIL_WEIGHT {
                let est = self.pot_estimate_ms(p_u, p_sec);
                pot_min = Some(pot_min.map_or(est, |prev| prev.min(est)));
            }
        }
        pot_min.map_or(q_emp, |pot| q_emp.max(pot))
    }

    /// Deterministic mapping from statistical quantile `Q_{1 - p_sec}` to
    /// `target_ms`: adds only `EXPAND_BELOW_MS` (the lower edge of the bit-exact
    /// `Normal` deadband) so `window_max_ms >= Q_{1 - p_sec}` holds everywhere
    /// inside steady-state playback without heuristic padding.
    fn target_ms(&self, min_target_ms: u32, max_target_ms: u32) -> u32 {
        if self.w_total <= 0.0 {
            return min_target_ms;
        }
        let q = self.estimated_peak_ms().ceil().clamp(0.0, 10_000.0) as u32;
        q.saturating_add(EXPAND_BELOW_MS)
            .clamp(min_target_ms, max_target_ms)
    }
}

pub(super) struct AdaptivePacer {
    target_ms: u32,
    mode: RegulationMode,
    rebuffering: bool,
    /// True after a clean trailing-silence drain during warm WASAPI standby so
    /// resuming playback (e.g. next track or unpause) rebuilds `target_ms`
    /// cleanly without intro time-stretching or a 10 ms bare-ring cliff.
    warm_resuming: bool,
    prebuffer_since: Option<Instant>,
    prebuffer_last_growth: Option<(usize, Instant)>,
    underruns: u64,
    expand_frames: u64,
    compress_frames: u64,
    clean_frames: u64,
    decay_min_frames: u32,
    since_last_bump_frames: u64,
    silent_tail_frames: u32,
    quiet_tail_frames: u32,
    fade_in_pos: u32,
    last_arrival: Option<Instant>,
    envelope: EnvelopeWindow,
    jitter: JitterEstimator,
    /// Last two unmodified source frames consumed from `queue` (`src_prev[1]`
    /// immediately precedes `queue[0]`), anchoring the 4-point Catmull-Rom stencil.
    src_prev: [[i16; 2]; 2],
    /// Fractional sample position in `[0.0, 1.0)` between `queue[0]` and `queue[1]`.
    phase: f64,
    /// Current slewed resampling step (`1.0` = bit-exact).
    step: f64,
}

impl Default for AdaptivePacer {
    fn default() -> Self {
        Self {
            target_ms: MIN_TARGET_MS,
            mode: RegulationMode::Normal,
            rebuffering: false,
            warm_resuming: false,
            prebuffer_since: None,
            prebuffer_last_growth: None,
            underruns: 0,
            expand_frames: 0,
            compress_frames: 0,
            clean_frames: 0,
            decay_min_frames: u32::MAX,
            since_last_bump_frames: PROACTIVE_BUMP_COOLDOWN_FRAMES,
            silent_tail_frames: SILENT_TAIL_FRAMES,
            quiet_tail_frames: QUIET_BOUNDARY_FRAMES as u32,
            fade_in_pos: FADE_FRAMES,
            last_arrival: None,
            envelope: EnvelopeWindow::default(),
            jitter: JitterEstimator::default(),
            src_prev: [[0, 0]; 2],
            phase: 0.0,
            step: 1.0,
        }
    }
}

impl AdaptivePacer {
    /// Observe an incoming packet arrival timestamp so sudden Wi-Fi/Tailscale
    /// burst pauses proactively widen `target_ms` before the hardware ring runs dry.
    pub fn observe_arrival(&mut self, now: Instant, discontinuity: bool) {
        if !discontinuity && let Some(prev) = self.last_arrival {
            let gap_ms = now.saturating_duration_since(prev).as_millis() as u32;
            self.observe_gap_ms(gap_ms);
        }
        self.last_arrival = Some(now);
    }

    /// Observe an explicit continuous-stream inter-arrival gap in milliseconds
    /// measured on the packet producer thread (excluding deliberate source
    /// `discontinuity` pauses).
    pub fn observe_gap_ms(&mut self, gap_ms: u32) {
        if !(1..=1_000).contains(&gap_ms) {
            return;
        }
        self.jitter.observe_gap_ms(gap_ms);
        // Immediate shock protection (before the current 1-second histogram
        // epoch closes): map raw shock via deterministic deadband offset
        // (`EXPAND_BELOW_MS = 15 ms`) plus half-quantum (`5 ms`).
        let shock = gap_ms
            .saturating_add(EXPAND_BELOW_MS + 5)
            .clamp(MIN_TARGET_MS, MAX_TARGET_MS);
        self.maybe_raise_target(shock);
    }

    fn maybe_raise_target(&mut self, desired_ms: u32) {
        let clamped = desired_ms.clamp(MIN_TARGET_MS, MAX_TARGET_MS);
        if self.target_ms < MAX_TARGET_MS
            && clamped >= self.target_ms.saturating_add(15).min(MAX_TARGET_MS)
        {
            self.target_ms = clamped;
            self.clean_frames = 0;
            self.decay_min_frames = u32::MAX;
            self.since_last_bump_frames = 0;
        }
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    pub fn expand_frames(&self) -> u64 {
        self.expand_frames
    }

    pub fn compress_frames(&self) -> u64 {
        self.compress_frames
    }

    pub fn needs_prebuffer(&self) -> bool {
        self.rebuffering || self.warm_resuming
    }

    pub fn is_warm_resuming(&self) -> bool {
        self.warm_resuming
    }

    /// Observe an instantaneous total buffered depth (`wasapi_padding + queue`)
    /// without consuming frames so post-burst arrival peaks are captured in
    /// `window_max_ms` even when WASAPI padding is already full.
    pub fn observe_level(&mut self, total_frames: u32) {
        if !self.needs_prebuffer() {
            self.envelope.observe_level(total_frames);
        }
    }

    #[cfg(test)]
    pub fn is_rebuffering(&self) -> bool {
        self.rebuffering
    }

    /// Required queued frames before starting (or resuming after silence/underrun).
    /// Prebuffering straight to working `target_ms` lets playback begin bit-exact
    /// from frame 0 without intro stretching or post-underrun thrashing.
    pub fn prebuffer_frames(&self, max_queue_frames: usize) -> usize {
        let ms = if self.rebuffering {
            self.target_ms
                .saturating_sub(15)
                .clamp(80, MAX_TARGET_MS - 15)
        } else {
            self.target_ms.clamp(MIN_TARGET_MS, MAX_START_PREBUFFER_MS)
        };
        let desired = (ms * FRAMES_PER_MS) as usize;
        let cap = max_queue_frames.saturating_sub((FRAMES_PER_MS * 20) as usize);
        desired.min(cap.max(1)).max(1)
    }

    /// Whether a waiting (cold-start, warm-resuming, or rebuffering) stream
    /// should begin pulling frames now, or else how long to wait before
    /// flushing a short UI burst.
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
            self.finish_prebuffer();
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
        let quiet_limit = Duration::from_millis(if self.rebuffering {
            REBUFFER_QUIET_FLUSH_MS
        } else {
            COLD_START_QUIET_FLUSH_MS
        });
        let needed_ms = (needed as u64).div_ceil(u64::from(FRAMES_PER_MS));
        let total_limit = Duration::from_millis(needed_ms + PREBUFFER_EXTRA_WAIT_MS);
        let total_elapsed = now.saturating_duration_since(since);
        if quiet_for >= quiet_limit || total_elapsed >= total_limit {
            self.finish_prebuffer();
            return Ok(());
        }
        let rem_quiet = quiet_limit.saturating_sub(quiet_for);
        let rem_total = total_limit.saturating_sub(total_elapsed);
        Err(Some(rem_quiet.min(rem_total)))
    }

    fn finish_prebuffer(&mut self) {
        self.rebuffering = false;
        self.warm_resuming = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.envelope.reset();
        self.decay_min_frames = u32::MAX;
        self.phase = 0.0;
        self.step = 1.0;
        self.mode = RegulationMode::Normal;
    }

    /// Called whenever the WASAPI hardware render ring hits zero (`padding == 0`)
    /// during active playback — even if `queue` already holds lookahead or a
    /// newly arrived burst. Returns `true` if this was a genuine active-audio
    /// underrun (bumping `target_ms`, entering rebuffering, and arming a 2 ms
    /// click-free fade-in), or `false` if the stream had already drained through
    /// trailing silence (entering warm prebuffer).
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
                self.envelope.reset();
                self.decay_min_frames = u32::MAX;
                self.src_prev = [[0, 0]; 2];
                self.phase = 0.0;
                self.step = 1.0;
            }
            return false;
        }
        self.underruns = self.underruns.saturating_add(1);
        // Avoid double-bumping when a delayed burst landed on the exact same
        // wake that `padding` hit 0 and `observe_gap_ms` already widened target.
        if self.since_last_bump_frames > 0 {
            self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
            self.since_last_bump_frames = 0;
        }
        self.clean_frames = 0;
        self.decay_min_frames = u32::MAX;
        self.rebuffering = true;
        self.warm_resuming = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.fade_in_pos = 0;
        self.mode = RegulationMode::Normal;
        self.envelope.reset();
        self.src_prev = [[0, 0]; 2];
        self.phase = 0.0;
        self.step = 1.0;
        true
    }

    /// Reset transient state when WASAPI stops after prolonged idle silence.
    pub fn on_idle_stop(&mut self) {
        self.target_ms = MIN_TARGET_MS;
        self.clean_frames = 0;
        self.decay_min_frames = u32::MAX;
        self.since_last_bump_frames = PROACTIVE_BUMP_COOLDOWN_FRAMES;
        self.rebuffering = false;
        self.warm_resuming = false;
        self.prebuffer_since = None;
        self.prebuffer_last_growth = None;
        self.mode = RegulationMode::Normal;
        self.fade_in_pos = FADE_FRAMES;
        self.silent_tail_frames = SILENT_TAIL_FRAMES;
        self.quiet_tail_frames = QUIET_BOUNDARY_FRAMES as u32;
        self.last_arrival = None;
        self.envelope.reset();
        self.jitter.reset();
        self.src_prev = [[0, 0]; 2];
        self.phase = 0.0;
        self.step = 1.0;
    }

    fn update_mode(&mut self, fallback_level_ms: u32) -> RegulationMode {
        let has_envelope = self.envelope.observed_frames() >= ENVELOPE_MIN_OBSERVED_FRAMES;
        let window_max_ms = self.envelope.max_ms().unwrap_or(fallback_level_ms);
        let window_min_ms = self.envelope.min_ms().unwrap_or(fallback_level_ms);
        self.mode = match self.mode {
            RegulationMode::Normal => {
                if has_envelope && window_max_ms < self.target_ms.saturating_sub(EXPAND_BELOW_MS) {
                    RegulationMode::Expand
                } else if has_envelope
                    && window_max_ms > self.target_ms.saturating_add(COMPRESS_ABOVE_MS)
                    && window_min_ms >= COMPRESS_SAFE_MIN_MS
                {
                    RegulationMode::Compress
                } else {
                    RegulationMode::Normal
                }
            }
            RegulationMode::Expand => {
                if window_max_ms >= self.target_ms {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Expand
                }
            }
            RegulationMode::Compress => {
                if window_max_ms <= self.target_ms.saturating_add(COMPRESS_EXIT_ABOVE_MS)
                    || window_min_ms < COMPRESS_SAFE_MIN_MS
                {
                    RegulationMode::Normal
                } else {
                    RegulationMode::Compress
                }
            }
        };
        self.mode
    }

    fn try_snap_phase_to_integer(&mut self, mode: RegulationMode, queue: &mut Queue) {
        if mode != RegulationMode::Normal || (self.step - 1.0).abs() > PHASE_ALIGN_STEP_DELTA + 1e-6
        {
            return;
        }
        if self.phase <= PHASE_SNAP_EPS {
            self.phase = 0.0;
            self.step = 1.0;
        } else if self.phase >= 1.0 - PHASE_SNAP_EPS
            && let Some(popped) = queue.pop_frame()
        {
            self.push_src_prev(popped);
            self.phase = 0.0;
            self.step = 1.0;
        }
    }

    /// Pull up to `max_out_frames` stereo frames from `queue` into `out`.
    /// Runs a 100% bit-exact `memcpy` inside the envelope deadband; outside the
    /// deadband, adjusts silence spans first and otherwise applies smooth
    /// 4-point Catmull-Rom cubic micro-resampling (`<= 3.5 cents`).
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
        let level_ms = total_frames / FRAMES_PER_MS;

        // Proactively widen the jitter cushion if active playback dips near empty.
        if total_frames < LOW_WATER_MS * FRAMES_PER_MS
            && self.silent_tail_frames < SILENT_TAIL_FRAMES
            && self.since_last_bump_frames >= PROACTIVE_BUMP_COOLDOWN_FRAMES
        {
            self.target_ms = (self.target_ms + TARGET_STEP_UP_MS).min(MAX_TARGET_MS);
            self.clean_frames = 0;
            self.decay_min_frames = u32::MAX;
            self.since_last_bump_frames = 0;
        }

        let queue_before = queue.frames();
        let mut backlog_trimmed = 0usize;
        let mut prefix_out = 0usize;

        // Post-freeze backlog cap: if a multi-second link stall dumps a huge
        // burst into `Queue`, crossfade-trim excess backlog back toward
        // `target_ms + 30 ms` in 4 ms with zero click instead of lagging half
        // a second behind video for minutes.
        let trim_limit_frames = self
            .target_ms
            .saturating_add(BACKLOG_TRIM_ABOVE_MS)
            .saturating_mul(FRAMES_PER_MS);
        if total_frames > trim_limit_frames
            && max_out_frames >= CROSSFADE_FRAMES
            && self.fade_in_pos >= FADE_FRAMES
        {
            let goal_frames = self
                .target_ms
                .saturating_add(BACKLOG_TRIM_GOAL_ABOVE_MS)
                .saturating_mul(FRAMES_PER_MS);
            let desired_drop = total_frames.saturating_sub(goal_frames) as usize;
            let max_droppable = queue.frames().saturating_sub(CROSSFADE_FRAMES + 3);
            let drop_n = desired_drop.min(max_droppable);
            if drop_n >= BACKLOG_TRIM_MIN_DROP_FRAMES {
                out.reserve(CROSSFADE_FRAMES * FRAME_BYTES);
                let denom = (CROSSFADE_FRAMES + 1) as f64;
                for i in 0..CROSSFADE_FRAMES {
                    let old = queue.peek_frame(i).unwrap();
                    let new = queue.peek_frame(drop_n + i).unwrap();
                    let alpha = (i + 1) as f64 / denom;
                    let inv = 1.0 - alpha;
                    let blended = [
                        (f64::from(old[0]) * inv + f64::from(new[0]) * alpha)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16,
                        (f64::from(old[1]) * inv + f64::from(new[1]) * alpha)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16,
                    ];
                    self.emit_frame(blended, out);
                }
                if let Some(prev0) = queue.peek_frame(drop_n + CROSSFADE_FRAMES - 2) {
                    self.push_src_prev(prev0);
                }
                if let Some(prev1) = queue.peek_frame(drop_n + CROSSFADE_FRAMES - 1) {
                    self.push_src_prev(prev1);
                }
                queue.discard_frames(drop_n + CROSSFADE_FRAMES);
                self.phase = 0.0;
                self.step = 1.0;
                self.mode = RegulationMode::Normal;
                self.envelope.reset();
                backlog_trimmed = drop_n;
                prefix_out = CROSSFADE_FRAMES;
            }
        }

        let mode = if backlog_trimmed > 0 {
            RegulationMode::Normal
        } else {
            self.update_mode(level_ms)
        };
        self.try_snap_phase_to_integer(mode, queue);
        let bit_exact_state = self.phase == 0.0 && (self.step - 1.0).abs() < 1e-9;

        // Silence-first transparent adjustment (0 cents, zero artifacts).
        if backlog_trimmed == 0 && bit_exact_state && self.fade_in_pos >= FADE_FRAMES {
            match mode {
                RegulationMode::Expand if self.can_silence_pad(queue) => {
                    let pad = SILENCE_PAD_FRAMES.min(max_out_frames);
                    out.resize(pad * FRAME_BYTES, 0);
                    self.observe_quiet_zeros(pad);
                    prefix_out = pad;
                }
                RegulationMode::Compress if self.can_silence_drop(queue) => {
                    let drop_n = SILENCE_PAD_FRAMES.min(queue.frames().saturating_sub(3));
                    queue.discard_frames(drop_n);
                }
                _ => {}
            }
        }

        let remaining_out = max_out_frames.saturating_sub(prefix_out);
        let use_fast_path = mode == RegulationMode::Normal
            && self.phase == 0.0
            && (self.step - 1.0).abs() < 1e-9
            && self.fade_in_pos >= FADE_FRAMES;

        let produced = if remaining_out == 0 {
            prefix_out
        } else if use_fast_path {
            let frames = remaining_out.min(queue.frames());
            let start_byte = out.len();
            out.resize(start_byte + frames * FRAME_BYTES, 0);
            queue.fill(&mut out[start_byte..]);
            self.observe_raw_bytes(&out[start_byte..]);
            prefix_out + frames
        } else {
            out.reserve(remaining_out * FRAME_BYTES);
            let mut written = prefix_out;
            while written < max_out_frames {
                if queue.frames() == 0 {
                    break;
                }
                self.try_snap_phase_to_integer(mode, queue);
                if queue.frames() == 0 {
                    break;
                }
                // Re-enter bit-exact `memcpy` fast path immediately once aligned.
                if mode == RegulationMode::Normal
                    && self.fade_in_pos >= FADE_FRAMES
                    && self.phase == 0.0
                    && (self.step - 1.0).abs() < 1e-9
                {
                    let rem = (max_out_frames - written).min(queue.frames());
                    if rem > 0 {
                        let start_byte = out.len();
                        out.resize(start_byte + rem * FRAME_BYTES, 0);
                        queue.fill(&mut out[start_byte..]);
                        self.observe_raw_bytes(&out[start_byte..]);
                        written += rem;
                    }
                    break;
                }

                // Target rate: smooth micro-resampling outside deadband; in
                // Normal mode, first slew `step` back into the gentle alignment
                // band (`±0.05%`), then walk `phase` monotonically to the
                // nearest integer boundary (`0.0` or `1.0`).
                let target_step = match mode {
                    RegulationMode::Expand => EXPAND_STEP,
                    RegulationMode::Compress => COMPRESS_STEP,
                    RegulationMode::Normal => {
                        if self.phase == 0.0
                            || (self.step - 1.0).abs() > PHASE_ALIGN_STEP_DELTA + 1e-6
                        {
                            1.0
                        } else if self.phase >= 0.5 {
                            1.0 + PHASE_ALIGN_STEP_DELTA
                        } else {
                            1.0 - PHASE_ALIGN_STEP_DELTA
                        }
                    }
                };
                if self.step < target_step {
                    self.step = (self.step + STEP_SLEW_PER_FRAME).min(target_step);
                } else if self.step > target_step {
                    self.step = (self.step - STEP_SLEW_PER_FRAME).max(target_step);
                }

                let resampling = self.phase > 0.0 || (self.step - 1.0).abs() >= 1e-9;
                let mut frame = if resampling {
                    if queue.frames() < 3 {
                        // Preserve 1-2 cubic lookahead frames while WASAPI still
                        // holds audio so arriving packets continue seamlessly;
                        // only drain forward once hardware padding is empty so
                        // end-of-stream never strands orphan frames in `queue`.
                        if wasapi_padding_frames as usize + written > 0 {
                            break;
                        }
                        if self.phase >= 0.5
                            && let Some(skipped) = queue.pop_frame()
                        {
                            self.push_src_prev(skipped);
                        }
                        self.phase = 0.0;
                        self.step = 1.0;
                        let Some(popped) = queue.pop_frame() else {
                            break;
                        };
                        self.push_src_prev(popped);
                        popped
                    } else {
                        let s0 = self.src_prev[1];
                        let s1 = queue.peek_frame(0).unwrap();
                        let s2 = queue.peek_frame(1).unwrap();
                        let s3 = queue.peek_frame(2).unwrap();
                        let sample = catmull_rom_stereo(s0, s1, s2, s3, self.phase);
                        self.phase += self.step;
                        let advance = self.phase.floor() as usize;
                        if advance > 0 {
                            self.phase -= advance as f64;
                            for _ in 0..advance {
                                if let Some(popped) = queue.pop_frame() {
                                    self.push_src_prev(popped);
                                }
                            }
                        }
                        sample
                    }
                } else {
                    let Some(popped) = queue.pop_frame() else {
                        break;
                    };
                    self.push_src_prev(popped);
                    popped
                };

                if self.fade_in_pos < FADE_FRAMES {
                    let gain = f64::from(self.fade_in_pos) / f64::from(FADE_FRAMES);
                    self.fade_in_pos += 1;
                    frame = [
                        (f64::from(frame[0]) * gain).round() as i16,
                        (f64::from(frame[1]) * gain).round() as i16,
                    ];
                }
                self.emit_frame(frame, out);
                written += 1;
            }
            written
        };

        let consumed = queue_before.saturating_sub(queue.frames());
        let net_delta = produced as i32 - consumed as i32;
        if net_delta > 0 {
            self.expand_frames = self.expand_frames.saturating_add(net_delta as u64);
        } else if net_delta < 0 {
            self.compress_frames = self.compress_frames.saturating_add((-net_delta) as u64);
        }

        if produced > 0 {
            let observed_total = total_frames.saturating_sub(backlog_trimmed as u32);
            let envelope_shift = net_delta.saturating_add(backlog_trimmed as i32);
            self.envelope.observe(observed_total, produced as u32);
            self.envelope.shift_delta(envelope_shift);
            if self.silent_tail_frames < SILENT_TAIL_FRAMES {
                self.decay_min_frames = self.decay_min_frames.min(observed_total);
            }
            self.since_last_bump_frames =
                self.since_last_bump_frames.saturating_add(produced as u64);
            if self.jitter.advance_frames(produced as u32) {
                let stat_target = self.jitter.target_ms(MIN_TARGET_MS, MAX_TARGET_MS);
                self.maybe_raise_target(stat_target);
            }
            self.clean_frames = self.clean_frames.saturating_add(produced as u64);
            if self.clean_frames >= DECAY_CLEAN_FRAMES {
                self.clean_frames = 0;
                let safe_to_decay = self.decay_min_frames == u32::MAX
                    || self.decay_min_frames >= DECAY_SAFE_FLOOR_MS * FRAMES_PER_MS;
                self.decay_min_frames = u32::MAX;
                let floor_ms = self.jitter.target_ms(MIN_TARGET_MS, MAX_TARGET_MS);
                if safe_to_decay && self.target_ms > floor_ms {
                    let step_down = if self.target_ms > floor_ms.saturating_add(60) {
                        TARGET_FAST_STEP_DOWN_MS
                    } else {
                        TARGET_STEP_DOWN_MS
                    };
                    self.target_ms = self.target_ms.saturating_sub(step_down).max(floor_ms);
                }
            }
        }
        produced
    }

    fn can_silence_pad(&self, queue: &Queue) -> bool {
        if self.quiet_tail_frames < QUIET_BOUNDARY_FRAMES as u32
            || queue.frames() < QUIET_BOUNDARY_FRAMES
        {
            return false;
        }
        (0..QUIET_BOUNDARY_FRAMES).all(|i| {
            queue.peek_frame(i).is_some_and(|f| {
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            })
        })
    }

    fn can_silence_drop(&self, queue: &Queue) -> bool {
        let needed = SILENCE_PAD_FRAMES + QUIET_BOUNDARY_FRAMES;
        if queue.frames() < needed {
            return false;
        }
        (0..needed).all(|i| {
            queue.peek_frame(i).is_some_and(|f| {
                f[0].unsigned_abs() <= QUIET_SPLICE_PEAK && f[1].unsigned_abs() <= QUIET_SPLICE_PEAK
            })
        })
    }

    fn push_src_prev(&mut self, frame: [i16; 2]) {
        self.src_prev[0] = self.src_prev[1];
        self.src_prev[1] = frame;
    }

    fn emit_frame(&mut self, frame: [i16; 2], out: &mut Vec<u8>) {
        self.observe_frame_levels(frame);
        out.extend_from_slice(&frame[0].to_le_bytes());
        out.extend_from_slice(&frame[1].to_le_bytes());
    }

    fn observe_quiet_zeros(&mut self, frames: usize) {
        let n = frames.min(u32::MAX as usize) as u32;
        self.silent_tail_frames = self
            .silent_tail_frames
            .saturating_add(n)
            .min(SILENT_TAIL_FRAMES);
        self.quiet_tail_frames = self
            .quiet_tail_frames
            .saturating_add(n)
            .min(QUIET_BOUNDARY_FRAMES as u32);
    }

    fn observe_frame_levels(&mut self, frame: [i16; 2]) {
        let peak = frame[0].unsigned_abs().max(frame[1].unsigned_abs());
        if peak <= SILENCE_PEAK_THRESHOLD {
            self.silent_tail_frames = self
                .silent_tail_frames
                .saturating_add(1)
                .min(SILENT_TAIL_FRAMES);
        } else {
            self.silent_tail_frames = 0;
        }
        if peak <= QUIET_SPLICE_PEAK {
            self.quiet_tail_frames = self
                .quiet_tail_frames
                .saturating_add(1)
                .min(QUIET_BOUNDARY_FRAMES as u32);
        } else {
            self.quiet_tail_frames = 0;
        }
    }

    fn observe_raw_bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.as_chunks::<4>().0 {
            let frame = [
                i16::from_le_bytes([chunk[0], chunk[1]]),
                i16::from_le_bytes([chunk[2], chunk[3]]),
            ];
            self.push_src_prev(frame);
            self.observe_frame_levels(frame);
        }
    }
}

#[inline]
fn catmull_rom_sample(y0: f64, y1: f64, y2: f64, y3: f64, t: f64) -> i16 {
    let t2 = t * t;
    let t3 = t2 * t;
    let val = 0.5
        * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3);
    val.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

#[inline]
fn catmull_rom_stereo(s0: [i16; 2], s1: [i16; 2], s2: [i16; 2], s3: [i16; 2], t: f64) -> [i16; 2] {
    [
        catmull_rom_sample(
            f64::from(s0[0]),
            f64::from(s1[0]),
            f64::from(s2[0]),
            f64::from(s3[0]),
            t,
        ),
        catmull_rom_sample(
            f64::from(s0[1]),
            f64::from(s1[1]),
            f64::from(s2[1]),
            f64::from(s3[1]),
            t,
        ),
    ]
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
    /// Create a fresh headless sink mirroring `Playback::render` (200 ms ring,
    /// 80 ms target hardware padding, 800 ms queue capacity).
    pub fn new() -> Self {
        let ring_capacity = FRAMES_PER_MS * 200;
        let target_padding = FRAMES_PER_MS * 80;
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
        self.push_with_discontinuity(pcm, false)
    }

    /// Push decoded PCM16 bytes with an explicit stream `discontinuity` flag so
    /// deliberate source silence/seek restarts do not masquerade as network gaps.
    pub fn push_with_discontinuity(
        &mut self,
        pcm: &[u8],
        discontinuity: bool,
    ) -> anyhow::Result<()> {
        self.push_at(pcm, Instant::now(), discontinuity)
    }

    /// Deterministic timestamped push for unit tests simulating exact burst timings.
    #[cfg(test)]
    fn push_at(&mut self, pcm: &[u8], now: Instant, discontinuity: bool) -> anyhow::Result<()> {
        self.pacer.observe_arrival(now, discontinuity);
        self.push_inner(pcm)
    }

    #[cfg(not(test))]
    fn push_at(&mut self, pcm: &[u8], now: Instant, discontinuity: bool) -> anyhow::Result<()> {
        self.pacer.observe_arrival(now, discontinuity);
        self.push_inner(pcm)
    }

    fn push_inner(&mut self, pcm: &[u8]) -> anyhow::Result<()> {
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
        if self.started && !self.pacer.needs_prebuffer() {
            let total_frames =
                ((self.ring_pcm.len() / FRAME_BYTES) as u32).saturating_add(after as u32);
            self.pacer.observe_level(total_frames);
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

        if self.started && !self.pacer.needs_prebuffer() && padding == 0 {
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

    /// Total active-audio underruns recorded by `AdaptivePacer`.
    pub fn underruns(&self) -> u64 {
        self.pacer.underruns()
    }

    /// Current adaptive target depth in milliseconds.
    pub fn target_ms(&self) -> u32 {
        self.pacer.target_ms()
    }

    /// Cumulative frames inserted by silence-pad or cubic micro-resampling.
    pub fn expand_frames(&self) -> u64 {
        self.pacer.expand_frames()
    }

    /// Cumulative frames removed by silence-drop or cubic micro-resampling.
    pub fn compress_frames(&self) -> u64 {
        self.pacer.compress_frames()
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

    /// Complex polyphonic signal: 55 Hz sub-bass + 440/554/659 Hz chord +
    /// asymmetric L/R phase + periodic percussive drum transients every 250 ms.
    fn polyphonic_music_bytes(start: usize, frames: usize) -> Vec<u8> {
        (start..start + frames)
            .flat_map(|i| {
                let t = i as f64 / 48_000.0;
                let sub = (t * 55.0 * std::f64::consts::TAU).sin() * 5_500.0;
                let c1 = (t * 440.0 * std::f64::consts::TAU).sin() * 3_500.0;
                let c2 = (t * 554.37 * std::f64::consts::TAU + 0.7).sin() * 2_800.0;
                let c3 = (t * 659.25 * std::f64::consts::TAU + 1.3).sin() * 2_500.0;
                let beat_pos = i % 12_000;
                let drum = if beat_pos < 240 {
                    let env = 1.0 - beat_pos as f64 / 240.0;
                    (t * 1_800.0 * std::f64::consts::TAU).sin() * 6_000.0 * env
                } else {
                    0.0
                };
                let l = (sub + c1 + c2 + drum)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                let r = (sub * 0.95 - c1 * 0.8 + c3 + drum * 0.7)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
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
    fn deadband_passes_through_bit_exact_and_cubic_resampler_stays_click_free_under_4_cents() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let pcm = dual_tone_bytes(0, 480 * 4, 12_000);
        queue.push(&pcm).unwrap();

        // Total buffered = 80 ms padding + 40 ms queue = 120 ms (inside deadband).
        let mut out = Vec::new();
        let n = pacer.pull_into(&mut queue, 480, 48 * 80, &mut out);
        assert_eq!(n, 480);
        assert_eq!(out, &pcm[..480 * FRAME_BYTES]);

        // Warm 400 ms envelope bit-exact, then force sustained Expand (3 s) and
        // Compress (3 s) and verify smooth cushion adjustment, <= 3.8 cents pitch
        // accuracy, and zero waveform clicks.
        let mut pacer = AdaptivePacer::default();
        let mut q = Queue::default();
        let mut rendered_i16 = Vec::new();
        let mut pos = 0usize;

        for _ in 0..40 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut q, 480, 48 * 120, &mut out);
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert_eq!(pacer.expand_frames(), 0);
        assert_eq!(pacer.compress_frames(), 0);

        // Expand phase: 3 seconds with low reported padding so window_max < target - 15.
        let exp_before = pacer.expand_frames();
        for _ in 0..300 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut q, 480, 48 * 50, &mut out);
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            pacer.expand_frames() > exp_before + 48 * 3,
            "cubic expand must steadily grow cushion (added={} frames)",
            pacer.expand_frames() - exp_before
        );

        // Compress phase: 3 seconds with high reported padding so window_max > target + 30.
        let cmp_before = pacer.compress_frames();
        for _ in 0..300 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut q, 480, 48 * 180, &mut out);
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }
        assert!(
            pacer.compress_frames() > cmp_before + 48 * 3,
            "cubic compress must steadily drain excess (removed={} frames)",
            pacer.compress_frames() - cmp_before
        );

        // Return to Normal deadband and verify smooth phase re-alignment back to bit-exact.
        for _ in 0..40 {
            q.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut q, 480, 48 * 120, &mut out);
            for c in out.as_chunks::<2>().0 {
                rendered_i16.push(i16::from_le_bytes(*c));
            }
        }

        let max_cents = max_pitch_error_cents_440(&rendered_i16);
        assert!(
            max_cents <= 3.8,
            "cubic micro-resampler must stay below 3.8 cents (measured {max_cents:.2} cents)"
        );

        // Verify zero clicks/pops across entry, expand, compress, and exit.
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
            "cubic micro-resampler must remain click-free (max adjacent delta={max_delta})"
        );
    }

    #[test]
    fn in_flight_wifi_burst_train_stays_bit_exact_with_zero_expand_compress_oscillation() {
        // Reproduces live Snapdragon Wi-Fi PSM / OBSS clumping (`30..80 ms`
        // zero-loss packet bursts every second over 30 s of polyphonic music).
        // Part A: Routine 40..60 ms zero-loss Wi-Fi bursts (arrival gaps up to 70 ms)
        // stay comfortably inside the 100 ms cushion -> 100% bit-exact (0 expand, 0 compress).
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut sent_pos = 0usize;
        let mut held_packets: Vec<Vec<u8>> = Vec::new();

        for tick in 0..3_000usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let pkt = polyphonic_music_bytes(sent_pos, 480);
            sent_pos += 480;

            let phase_in_sec = tick % 100;
            let burst_len = if (tick / 100) % 2 == 0 { 4 } else { 6 };
            if tick >= 50 && (20..20 + burst_len).contains(&phase_in_sec) {
                held_packets.push(pkt);
            } else {
                for delayed in held_packets.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, false).unwrap();
            }
            let _ = sink.render_tick(now, 480, &mut speaker);
        }

        assert_eq!(sink.underruns(), 0);
        assert_eq!(
            sink.expand_frames(),
            0,
            "routine <= 70 ms Wi-Fi gaps inside 100 ms cushion must stay 100% bit-exact"
        );
        assert_eq!(
            sink.compress_frames(),
            0,
            "routine Wi-Fi bursts must never trigger compress"
        );

        // Part B: Heavier 100 ms Wi-Fi bursts (110 ms arrival gaps, 20 ms trough)
        // smoothly widen target once and then settle 100% bit-exact with zero
        // pump-and-dump compress oscillation.
        for tick in 3_000..6_000usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let pkt = polyphonic_music_bytes(sent_pos, 480);
            sent_pos += 480;

            let phase_in_sec = tick % 100;
            if (20..30).contains(&phase_in_sec) {
                held_packets.push(pkt);
            } else {
                for delayed in held_packets.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, false).unwrap();
            }
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        let settled_exp = sink.expand_frames();
        let settled_cmp = sink.compress_frames();
        for tick in 6_000..7_500usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let pkt = polyphonic_music_bytes(sent_pos, 480);
            sent_pos += 480;

            let phase_in_sec = tick % 100;
            if (20..30).contains(&phase_in_sec) {
                held_packets.push(pkt);
            } else {
                for delayed in held_packets.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, false).unwrap();
            }
            let _ = sink.render_tick(now, 480, &mut speaker);
        }

        assert_eq!(sink.underruns(), 0);
        assert_eq!(
            sink.compress_frames(),
            0,
            "widening for 80 ms bursts must never overshoot into compress oscillation"
        );
        assert_eq!(
            sink.expand_frames(),
            settled_exp,
            "after widening for 80 ms bursts, playback must settle 100% bit-exact"
        );
        assert_eq!(sink.compress_frames(), settled_cmp);
    }

    #[test]
    fn clock_drift_under_concurrent_wifi_bursts_converges_without_oscillation() {
        // Simulate +200 ppm host clock faster than client clock over 180 s
        // (adds ~36 ms of real surplus) with concurrent 40 ms Wi-Fi bursts.
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut sent_pos = 0usize;
        let mut held: Vec<Vec<u8>> = Vec::new();

        for tick in 0..18_000usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            // Every 500 ticks (+5 s), host produces one extra 1 ms (48 frames) = +200 ppm.
            let extra = if tick > 0 && tick % 500 == 0 { 48 } else { 0 };
            let pkt = polyphonic_music_bytes(sent_pos, 480 + extra);
            sent_pos += 480 + extra;
            let phase = tick % 100;
            if tick >= 50 && (30..34).contains(&phase) {
                held.push(pkt);
            } else {
                for delayed in held.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, false).unwrap();
            }
            let _ = sink.render_tick(now, 480, &mut speaker);
        }

        assert_eq!(sink.underruns(), 0);
        assert_eq!(
            sink.expand_frames(),
            0,
            "positive clock drift must never bounce into expand"
        );
        assert!(
            sink.compress_frames() > 0,
            "sustained +200 ppm drift must smoothly compress excess"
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

        // Rebuffering resumes once (target_ms - 15) = 135 ms is queued so playback
        // restarts at working cushion without post-underrun thrashing.
        let now = Instant::now();
        assert!(pacer.check_prebuffer(48 * 80, 48 * 560, now).is_err());
        assert!(pacer.check_prebuffer(48 * 135, 48 * 560, now).is_ok());
        assert!(!pacer.is_rebuffering());

        // First frame after underrun starts at zero gain (smooth 2 ms fade-in).
        queue.push(&vec![0x7f; 480 * FRAME_BYTES]).unwrap();
        let produced = pacer.pull_into(&mut queue, 480, 48 * 80, &mut out);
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
        // A 20 ms UI click sits below 120 ms cold-start prebuffer, rides through
        // routine <= 100 ms Wi-Fi gaps, then flushes once quiet for 120 ms.
        assert!(pacer.check_prebuffer(48 * 20, 48 * 560, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 560, t0 + Duration::from_millis(80))
                .is_err()
        );
        assert!(
            pacer
                .check_prebuffer(48 * 20, 48 * 560, t0 + Duration::from_millis(125))
                .is_ok()
        );
    }

    #[test]
    fn sustained_clean_playback_decays_target_only_when_burst_troughs_stay_safe() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        queue.push(&dual_tone_bytes(0, 480 * 2, 8_000)).unwrap();
        pacer.pull_into(&mut queue, 480 * 2, 48 * 40, &mut out);
        assert!(pacer.on_empty_ring());
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS + TARGET_STEP_UP_MS);
        pacer.rebuffering = false;

        // If burst troughs dip below 50 ms during the 30 s window, target must NOT decay.
        let chunk = dual_tone_bytes(0, 480, 8_000);
        for i in 0..3_000 {
            queue.push(&chunk).unwrap();
            let pad = if i == 1_500 { 48 * 30 } else { 48 * 120 };
            pacer.pull_into(&mut queue, 480, pad, &mut out);
        }
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS + TARGET_STEP_UP_MS);

        // Once 30 s elapse with all troughs >= 50 ms, target decays smoothly by 10 ms.
        for _ in 0..3_000 {
            queue.push(&chunk).unwrap();
            pacer.pull_into(&mut queue, 480, 48 * 120, &mut out);
        }
        assert_eq!(
            pacer.target_ms(),
            MIN_TARGET_MS + TARGET_STEP_UP_MS - TARGET_STEP_DOWN_MS
        );
    }

    #[test]
    fn warm_standby_silence_drain_rebuilds_full_working_prebuffer_with_zero_intro_stretch() {
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut pos = 0usize;

        // Track 1: 2 s of music -> 200 ms silence hangover -> 2 s pause.
        for tick in 0..200usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            sink.push_at(&polyphonic_music_bytes(pos, 480), now, tick == 0)
                .unwrap();
            pos += 480;
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        for tick in 200..220usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            sink.push_at(&vec![0u8; 480 * FRAME_BYTES], now, false)
                .unwrap();
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        for tick in 220..420usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        assert_eq!(sink.underruns(), 0);
        assert_eq!(sink.target_ms(), MIN_TARGET_MS);

        // Track 2 resumes after pause with discontinuity=true -> must prebuffer to
        // working cushion and play bit-exact with zero intro expand/compress.
        for tick in 420..620usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            sink.push_at(&polyphonic_music_bytes(pos, 480), now, tick == 420)
                .unwrap();
            pos += 480;
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        assert_eq!(sink.underruns(), 0);
        assert_eq!(sink.target_ms(), MIN_TARGET_MS);
        assert_eq!(sink.expand_frames(), 0);
        assert_eq!(sink.compress_frames(), 0);
    }

    #[test]
    fn discontinuity_seek_never_bumps_target_while_continuous_340ms_stall_does() {
        let mut pacer = AdaptivePacer::default();
        let t0 = Instant::now();
        pacer.observe_arrival(t0, true);
        // Routine 50..80 ms jitter inside 100 ms cushion does not bump target.
        pacer.observe_arrival(t0 + Duration::from_millis(60), false);
        pacer.observe_arrival(t0 + Duration::from_millis(140), false);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);

        // Deliberate 240 ms seek/pause marked `discontinuity = true` must NOT bump target.
        pacer.observe_arrival(t0 + Duration::from_millis(380), true);
        assert_eq!(pacer.target_ms(), MIN_TARGET_MS);

        // Genuine continuous 390 ms network stall (`discontinuity = false`) bumps target to ceiling.
        pacer.observe_arrival(t0 + Duration::from_millis(770), false);
        assert_eq!(pacer.target_ms(), MAX_TARGET_MS);
    }

    #[test]
    fn near_miss_102ms_wifi_burst_draining_queue_leaves_wasapi_padding_intact_with_zero_click() {
        // Reproduces a 100 ms burst (arrival gap 110 ms) on a 120 ms cushion
        // (`70 ms` ring + `40 ms` queue = `110 ms` after tick 49) that drains
        // `queue` to 0 and dips WASAPI hardware padding down to 10 ms -> 8 ms
        // without hitting 0. Remaining hardware padding must stay untouched so
        // the delayed burst joins sample-exact with zero notch or hard click.
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut sent_pos = 0usize;
        let mut held: Vec<Vec<u8>> = Vec::new();

        for tick in 0..140usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let pkt = dual_tone_bytes(sent_pos, 480, 12_000);
            sent_pos += 480;
            // Hold 10 packets (ticks 50..60 -> 100 ms held), draining queue to 0 and
            // pulling WASAPI padding to 10 ms; probe mid-tick at 102 ms (padding 8 ms).
            if (50..60).contains(&tick) {
                held.push(pkt);
            } else {
                for delayed in held.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, false).unwrap();
            }
            if tick == 59 {
                // Consume 2 ms (96 frames) leaving 8 ms (< 10 ms) in ring with empty queue.
                let _ = sink.render_tick(now, 96, &mut speaker);
                // Render once more with queue empty and padding = 8 ms (< 10 ms).
                let _ = sink.render_tick(now + Duration::from_millis(2), 384, &mut speaker);
            } else {
                let _ = sink.render_tick(now, 480, &mut speaker);
            }
        }

        assert_eq!(sink.underruns(), 0);
        assert_eq!(sink.silence_fill_frames(), 0);

        let mut max_delta = 0i32;
        for frame in 1..(speaker.len() / 2) {
            let dl = (i32::from(speaker[frame * 2]) - i32::from(speaker[(frame - 1) * 2])).abs();
            let dr =
                (i32::from(speaker[frame * 2 + 1]) - i32::from(speaker[(frame - 1) * 2 + 1])).abs();
            max_delta = max_delta.max(dl).max(dr);
        }
        assert!(
            max_delta < 1_600,
            "near-miss burst draining queue must never inject a fade-out notch/click (max_delta={max_delta})"
        );
    }

    #[test]
    fn phase_realignment_converges_monotonically_to_bit_exact_from_both_sides_within_35ms() {
        for (start_phase, start_step) in [
            (0.25, 1.0),
            (0.85, 1.0),
            (0.25, EXPAND_STEP),
            (0.85, EXPAND_STEP),
            (0.25, COMPRESS_STEP),
            (0.85, COMPRESS_STEP),
        ] {
            let mut pacer = AdaptivePacer::default();
            let mut queue = Queue::default();
            let mut out = Vec::new();
            let mut pos = 0usize;

            // Seed steady Normal envelope, realistic `src_prev`, and a normal
            // queued cushion (10 ms) so cubic lookahead stays well-supplied.
            for _ in 0..40 {
                queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
                pos += 480;
                pacer.pull_into(&mut queue, 480, 48 * 120, &mut out);
            }
            queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;

            // Inject fractional phase + active slew state, then return to Normal deadband.
            pacer.phase = start_phase;
            pacer.step = start_step;
            pacer.mode = RegulationMode::Normal;

            let mut rendered = Vec::new();
            let mut aligned_after_ms = None;
            for ms in 0..45usize {
                queue.push(&dual_tone_bytes(pos, 48, 12_000)).unwrap();
                pos += 48;
                let n = pacer.pull_into(&mut queue, 48, 48 * 120, &mut out);
                assert_eq!(n, 48);
                for c in out.as_chunks::<2>().0 {
                    rendered.push(i16::from_le_bytes(*c));
                }
                if aligned_after_ms.is_none()
                    && pacer.phase == 0.0
                    && (pacer.step - 1.0).abs() < 1e-9
                {
                    aligned_after_ms = Some(ms + 1);
                }
            }

            let aligned_ms = aligned_after_ms.unwrap_or_else(|| {
                panic!(
                    "phase={start_phase}, step={start_step} failed to re-enter bit-exact mode (final phase={}, step={})",
                    pacer.phase, pacer.step
                )
            });
            assert!(
                aligned_ms <= 35,
                "phase={start_phase}, step={start_step} took too long to converge ({aligned_ms} ms > 35 ms)"
            );
            assert_eq!(pacer.phase, 0.0);
            assert!((pacer.step - 1.0).abs() < 1e-9);

            // Verify zero clicks across realignment and snap boundary.
            let mut max_delta = 0i32;
            for frame in 1..(rendered.len() / 2) {
                let dl =
                    (i32::from(rendered[frame * 2]) - i32::from(rendered[(frame - 1) * 2])).abs();
                let dr = (i32::from(rendered[frame * 2 + 1])
                    - i32::from(rendered[(frame - 1) * 2 + 1]))
                .abs();
                max_delta = max_delta.max(dl).max(dr);
            }
            assert!(
                max_delta < 1_600,
                "phase realignment from ({start_phase}, {start_step}) caused click (max_delta={max_delta})"
            );

            // Subsequent pulls must be 100% bit-exact (`memcpy` fast path).
            let exact_pkt = dual_tone_bytes(pos, 480, 12_000);
            queue.clear();
            queue.push(&exact_pkt).unwrap();
            let n = pacer.pull_into(&mut queue, 480, 48 * 120, &mut out);
            assert_eq!(n, 480);
            assert_eq!(out, exact_pkt);
        }
    }

    #[test]
    fn resampler_preserves_cubic_lookahead_when_queue_dips_below_three_frames() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        let mut pos = 0usize;

        for _ in 0..40 {
            queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut queue, 480, 48 * 100, &mut out);
        }

        // Put resampler at `phase = 0.85` with only 2 frames remaining in queue.
        pacer.phase = 0.85;
        pacer.step = EXPAND_STEP;
        pacer.mode = RegulationMode::Expand;
        queue.clear();
        queue.push(&dual_tone_bytes(pos, 2, 12_000)).unwrap();
        pos += 2;

        // While WASAPI still holds padding, the 2 lookahead frames stay untouched.
        let n = pacer.pull_into(&mut queue, 480, 48 * 20, &mut out);
        assert_eq!(n, 0);
        assert_eq!(queue.frames(), 2);
        assert!((pacer.phase - 0.85).abs() < 1e-9);

        // Once the next packet lands, resampling resumes smoothly with zero step-back.
        queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
        pos += 480;
        let n = pacer.pull_into(&mut queue, 480, 48 * 20, &mut out);
        assert_eq!(n, 480);
        let mut rendered = Vec::new();
        for c in out.as_chunks::<2>().0 {
            rendered.push(i16::from_le_bytes(*c));
        }
        let mut max_delta = 0i32;
        for frame in 1..(rendered.len() / 2) {
            let dl = (i32::from(rendered[frame * 2]) - i32::from(rendered[(frame - 1) * 2])).abs();
            let dr = (i32::from(rendered[frame * 2 + 1])
                - i32::from(rendered[(frame - 1) * 2 + 1]))
            .abs();
            max_delta = max_delta.max(dl).max(dr);
        }
        assert!(max_delta < 1_600);

        // If WASAPI padding truly hits 0 with 2 frames left at `phase = 0.85`,
        // forward drain empties `queue` cleanly so `on_empty_ring()` cannot stall.
        pacer.phase = 0.85;
        pacer.step = EXPAND_STEP;
        queue.clear();
        queue.push(&dual_tone_bytes(pos, 2, 12_000)).unwrap();
        let drained = pacer.pull_into(&mut queue, 480, 0, &mut out);
        assert_eq!(drained, 1);
        assert_eq!(queue.frames(), 0);
        assert_eq!(pacer.phase, 0.0);
        assert_eq!(pacer.step, 1.0);
    }

    #[test]
    fn observe_level_captures_post_burst_peak_even_when_wasapi_padding_is_full() {
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        let mut pos = 0usize;

        // Every 10 ms: packet lands raising total depth to 120 ms (`observe_level`),
        // while `pull_into` only runs 10 ms later at 100 ms (`target - 20 ms`).
        // Because `observe_level` captures the true 120 ms upper envelope, `pacer`
        // stays 100% bit-exact instead of falsely entering `Expand`.
        for _ in 0..100 {
            pacer.observe_level(48 * 120);
            queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut queue, 480, 48 * 90, &mut out);
        }
        assert_eq!(pacer.expand_frames(), 0);
        assert_eq!(pacer.compress_frames(), 0);
    }

    #[test]
    fn hardware_empty_with_queued_frames_records_underrun_and_fades_in_cleanly() {
        // Reproduces both L67 (delayed burst already landed in Queue when render
        // wakes to `padding == 0`) and L89 (`queue` held 2 cubic lookahead frames
        // when `padding` hit 0): hardware ring emptying during active audio MUST
        // record an underrun, bump target_ms, and resume with a click-free 2 ms fade-in.
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut pos = 0usize;

        for tick in 0..40usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            sink.push_at(&dual_tone_bytes(pos, 480, 12_000), now, tick == 0)
                .unwrap();
            pos += 480;
            let _ = sink.render_tick(now, 480, &mut speaker);
        }
        assert_eq!(sink.underruns(), 0);

        // Simulate a 90 ms OS/DPC wakeup delay that drains WASAPI's 80 ms ring
        // completely to `padding == 0` while `Queue` still holds active audio!
        sink.ring_pcm.clear();
        assert!(sink.queue.frames() > 0);
        let before_resume = speaker.len();
        let now = t0 + Duration::from_millis(400);
        let tick = sink.render_tick(now, 480, &mut speaker);
        assert_eq!(tick.underruns, 1);
        assert_eq!(tick.target_ms, MIN_TARGET_MS + TARGET_STEP_UP_MS);

        // Ensure enough frames arrive to clear rebuffering and verify the first
        // emitted sample starts at 0 (smooth 2 ms fade-in, no hard click).
        for i in 1..=20usize {
            let t = now + Duration::from_millis(i as u64 * 10);
            sink.push_at(&dual_tone_bytes(pos, 480, 12_000), t, false)
                .unwrap();
            pos += 480;
            let _ = sink.render_tick(t, 480, &mut speaker);
        }
        let resumed = &speaker[before_resume..];
        let first_nonzero = resumed.iter().position(|&s| s != 0).unwrap();
        assert!(
            resumed[first_nonzero].unsigned_abs() < 600,
            "resumed audio after hardware ring empty must fade in smoothly (first nonzero={})",
            resumed[first_nonzero]
        );
    }

    #[test]
    fn rebuffering_and_cold_start_ignore_transient_wifi_gaps_without_premature_flush() {
        // Reproduces L24 (35 ms cold-start Wi-Fi gap) and L286 (146 ms gap during
        // rebuffering): transient Wi-Fi pauses must not prematurely abort prebuffer.
        let mut pacer = AdaptivePacer::default();
        let t0 = Instant::now();
        assert!(pacer.check_prebuffer(48 * 70, 48 * 560, t0).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 70, 48 * 560, t0 + Duration::from_millis(90))
                .is_err(),
            "90 ms Wi-Fi gap during cold start must not flush prebuffer early"
        );

        // Enter rebuffering after active underrun (needs 135 ms).
        let mut q = Queue::default();
        let mut out = Vec::new();
        q.push(&dual_tone_bytes(0, 480 * 2, 12_000)).unwrap();
        pacer.pull_into(&mut q, 480 * 2, 48 * 80, &mut out);
        assert!(pacer.on_empty_ring());
        assert!(pacer.is_rebuffering());

        let t1 = t0 + Duration::from_secs(1);
        assert!(pacer.check_prebuffer(48 * 50, 48 * 560, t1).is_err());
        assert!(
            pacer
                .check_prebuffer(48 * 50, 48 * 560, t1 + Duration::from_millis(160))
                .is_err(),
            "160 ms Wi-Fi gap during rebuffering must not trigger double-underrun cascade"
        );
        assert!(
            pacer
                .check_prebuffer(48 * 135, 48 * 560, t1 + Duration::from_millis(170))
                .is_ok()
        );
    }

    #[test]
    fn post_freeze_backlog_crossfade_trims_to_working_depth_without_click() {
        // Reproduces L341: a multi-second freeze dumps ~480 ms of queued audio
        // into `Queue` (`total_frames = 500 ms` vs `target_ms = 200 ms`).
        // `pull_into` must crossfade-trim excess backlog down to `target + 30 ms`
        // immediately without an audible click.
        let mut pacer = AdaptivePacer::default();
        let mut queue = Queue::default();
        let mut out = Vec::new();
        let mut pos = 0usize;

        for _ in 0..40 {
            queue.push(&dual_tone_bytes(pos, 480, 12_000)).unwrap();
            pos += 480;
            pacer.pull_into(&mut queue, 480, 48 * 120, &mut out);
        }
        // Dump 400 ms of backlogged packets (total = 80 ms pad + 400 ms queue = 480 ms).
        queue.push(&dual_tone_bytes(pos, 48 * 400, 12_000)).unwrap();

        let n = pacer.pull_into(&mut queue, 480, 48 * 80, &mut out);
        assert_eq!(n, 480);
        let remaining_ms = 80 + (queue.frames() as u32 / FRAMES_PER_MS);
        assert!(
            remaining_ms <= pacer.target_ms() + BACKLOG_TRIM_GOAL_ABOVE_MS + 5,
            "post-freeze backlog must trim promptly (remaining_ms={remaining_ms}, target={})",
            pacer.target_ms()
        );
        assert!(pacer.compress_frames() >= 48 * 200);

        // Verify zero click across the 4 ms crossfade seam.
        let samples: Vec<i16> = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect();
        let mut max_delta = 0i32;
        for frame in 1..(samples.len() / 2) {
            let dl = (i32::from(samples[frame * 2]) - i32::from(samples[(frame - 1) * 2])).abs();
            let dr =
                (i32::from(samples[frame * 2 + 1]) - i32::from(samples[(frame - 1) * 2 + 1])).abs();
            max_delta = max_delta.max(dl).max(dr);
        }
        assert!(
            max_delta < 1_800,
            "backlog crossfade trim must stay click-free (max_delta={max_delta})"
        );
    }

    #[test]
    fn jitter_estimator_keeps_clean_lan_at_floor_and_avoids_bimodal_blowup() {
        // 1) Clean LAN (10..15 ms peaks) stays well below MIN_TARGET_MS.
        let mut lan = JitterEstimator::default();
        for i in 0..180u32 {
            lan.commit_second_peak(10 + (i % 6));
        }
        assert!(lan.estimated_peak_ms() < 30.0);
        assert_eq!(lan.target_ms(MIN_TARGET_MS, MAX_TARGET_MS), MIN_TARGET_MS);

        // 2) Bounded alternating 50/70 ms periodic bursts must never inflate past 70 ms.
        let mut periodic = JitterEstimator::default();
        for i in 0..180u32 {
            periodic.commit_second_peak(if i % 2 == 0 { 50 } else { 70 });
        }
        assert!(
            periodic.estimated_peak_ms() <= 75.0,
            "bounded periodic bursts over-inflated to {}",
            periodic.estimated_peak_ms()
        );
        assert_eq!(
            periodic.target_ms(MIN_TARGET_MS, MAX_TARGET_MS),
            MIN_TARGET_MS
        );

        // 3) Isolated 215 ms shock decaying on a 20 ms link must NEVER blow up
        // via bimodal POT valley inflation and must return to MIN_TARGET_MS once aged out.
        let mut shock = JitterEstimator::default();
        for _ in 0..90 {
            shock.commit_second_peak(20);
        }
        shock.commit_second_peak(215);
        for sec in 0..420 {
            let est = shock.estimated_peak_ms();
            assert!(
                est <= 220.0,
                "isolated 215 ms shock blew up to {est:.1} ms at decay sec {sec}"
            );
            shock.commit_second_peak(20);
        }
        assert_eq!(shock.target_ms(MIN_TARGET_MS, MAX_TARGET_MS), MIN_TARGET_MS);

        // 4) Three-mode bounded link (91% @ 20 ms, 5% @ 60 ms, 4% @ 180 ms)
        // must settle at the true 180 ms upper bound once p_u=0.05 is supported.
        let mut trimodal = JitterEstimator::default();
        for i in 0..300u32 {
            let slot = i % 100;
            let peak = if slot < 4 {
                180
            } else if slot < 9 {
                60
            } else {
                20
            };
            trimodal.commit_second_peak(peak);
        }
        assert!(
            trimodal.estimated_peak_ms() <= 185.0,
            "trimodal bounded link over-inflated to {:.1} ms",
            trimodal.estimated_peak_ms()
        );
    }

    #[test]
    fn jitter_estimator_handles_rare_bimodal_scans_heavy_exponential_tails_and_denormals() {
        // 1) Trap A: rare 300 ms scan (1 every 180 s = 0.55%/s >> p_sec 0.05%/s)
        // must NOT be diluted by 99.4% routine 20 ms seconds.
        let mut bimodal = JitterEstimator::default();
        for i in 0..360u32 {
            bimodal.commit_second_peak(if i % 180 == 179 { 300 } else { 20 });
        }
        assert!(
            bimodal.estimated_peak_ms() >= 295.0,
            "rare 300 ms scan was diluted to {}",
            bimodal.estimated_peak_ms()
        );
        assert!(bimodal.target_ms(MIN_TARGET_MS, MAX_TARGET_MS) >= 315);

        // 2) True exponential tail (deterministic stratified quantiles of Exp(beta=45 ms)):
        // two-point POT must proactively extrapolate to the 3%/min (~99.95%) tail
        // even though the empirical max sample in 120 samples is only ~215 ms.
        let mut exp_est = JitterEstimator::default();
        let n = 120usize;
        let beta = 45.0_f64;
        for k in 0..n {
            // Deterministic van der Corput / coprime permutation so exponential
            // decay weights every quantile evenly across recent time.
            let rank = (k * 37 + 13) % n;
            let u = (rank as f64 + 0.5) / n as f64;
            let g = (20.0 - beta * (1.0 - u).ln()).round() as u32;
            exp_est.commit_second_peak(g);
        }
        let est = exp_est.estimated_peak_ms();
        assert!(
            (280.0..=450.0).contains(&est),
            "exponential tail (beta=45ms) POT estimate out of expected range: {est:.1}ms"
        );

        // 3) Denormal float guard: after 10,000 epochs of 15 ms, old bins are exact 0.0.
        for _ in 0..10_000 {
            exp_est.commit_second_peak(15);
        }
        let sum_w: f64 = exp_est.bins.iter().map(|b| b.weight).sum();
        assert!((sum_w - exp_est.w_total).abs() < 1e-6);
        assert!(
            exp_est
                .bins
                .iter()
                .all(|b| b.weight == 0.0 || b.weight >= JITTER_DENORMAL_FLOOR)
        );
        assert_eq!(
            exp_est.target_ms(MIN_TARGET_MS, MAX_TARGET_MS),
            MIN_TARGET_MS
        );
    }

    #[test]
    fn repeated_300ms_wifi_scan_blackout_survives_second_blackout_without_underrun() {
        let mut sink = SoftwareSink::new();
        let mut speaker = Vec::new();
        let t0 = Instant::now();
        let mut sent_pos = 0usize;
        let mut held: Vec<Vec<u8>> = Vec::new();

        // 0..1000 ms: steady 10 ms music stream at MIN_TARGET_MS (120 ms).
        // 1000..1310 ms (ticks 100..131): first 310 ms radio blackout -> 1 underrun,
        // widens target_ms and rebuffers immediately from the landed 310 ms burst.
        // 7300..7600 ms (ticks 730..760): second 300 ms radio blackout 6 s later
        // -> must be absorbed with ZERO additional underrun!
        for tick in 0..1_200usize {
            let now = t0 + Duration::from_millis(tick as u64 * 10);
            let pkt = polyphonic_music_bytes(sent_pos, 480);
            sent_pos += 480;
            if (100..131).contains(&tick) || (730..760).contains(&tick) {
                held.push(pkt);
            } else {
                for delayed in held.drain(..) {
                    sink.push_at(&delayed, now, false).unwrap();
                }
                sink.push_at(&pkt, now, tick == 0).unwrap();
            }
            let _ = sink.render_tick(now, 480, &mut speaker);
        }

        assert_eq!(
            sink.underruns(),
            1,
            "first 310 ms blackout adapts target and absorbs the second 300 ms blackout 6 s later"
        );
        assert!(sink.target_ms() >= 320 && sink.target_ms() <= MAX_TARGET_MS);
        assert_eq!(sink.overrun_dropped_frames(), 0);
    }
}
