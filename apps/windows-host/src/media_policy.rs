//! Shared host media rate-control, bitrate-scaling, and pipelining policy.
//!
//! Exposed as a library module from `anyremote-windows-host` so both the
//! production host binary and the automated network/media benchmark harness
//! execute identical rate-control and quality-tier logic.

use anyremote_windows_video::VideoCodec;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Nominal video stream frame rate (`60 fps`).
pub const FRAME_RATE: [u32; 2] = [60, 1];
/// Per-frame nominal duration in 100 ns Media Foundation units.
pub const FRAME_DURATION_100NS: i64 = 166_667;
/// Explicit IDRs are requested on attach, reconfigure, focus promotion from
/// degraded reference, packet loss, and client recovery.
pub const GOP_FRAMES: u32 = 65_535;

/// Reference pixel count (`1920x1080`) for bitrate scaling.
pub const REFERENCE_PIXELS: u64 = 1920 * 1080;
/// Active focused view mean bitrate at 1080p.
pub const ACTIVE_REFERENCE_MEAN_BITRATE: u64 = 12_000_000;
/// Active focused view peak bitrate at 1080p.
pub const ACTIVE_REFERENCE_PEAK_BITRATE: u64 = 18_000_000;
/// Minimum active mean bitrate for small windows.
pub const ACTIVE_MIN_MEAN_BITRATE: u32 = 4_000_000;
/// Maximum active mean bitrate for high-DPI/4K windows.
pub const ACTIVE_MAX_MEAN_BITRATE: u32 = 28_000_000;
/// Minimum active peak bitrate for small windows.
pub const ACTIVE_MIN_PEAK_BITRATE: u32 = 7_000_000;
/// Maximum active peak bitrate for high-DPI/4K windows.
pub const ACTIVE_MAX_PEAK_BITRATE: u32 = 42_000_000;
/// Adaptive floor for active mean bitrate under severe congestion.
pub const ACTIVE_ADAPTIVE_FLOOR_MEAN: u32 = 2_000_000;
/// Adaptive floor for active peak bitrate under severe congestion.
pub const ACTIVE_ADAPTIVE_FLOOR_PEAK: u32 = 3_500_000;

/// Unfocused visible window mean bitrate at 1080p.
pub const BACKGROUND_REFERENCE_MEAN_BITRATE: u64 = 4_000_000;
/// Unfocused visible window peak bitrate at 1080p.
pub const BACKGROUND_REFERENCE_PEAK_BITRATE: u64 = 6_000_000;
/// Minimum background mean bitrate.
pub const BACKGROUND_MIN_MEAN_BITRATE: u32 = 2_500_000;
/// Maximum background mean bitrate.
pub const BACKGROUND_MAX_MEAN_BITRATE: u32 = 8_000_000;
/// Minimum background peak bitrate.
pub const BACKGROUND_MIN_PEAK_BITRATE: u32 = 4_000_000;
/// Maximum background peak bitrate.
pub const BACKGROUND_MAX_PEAK_BITRATE: u32 = 12_000_000;
/// Adaptive floor for background mean bitrate.
pub const BACKGROUND_ADAPTIVE_FLOOR_MEAN: u32 = 1_500_000;
/// Adaptive floor for background peak bitrate.
pub const BACKGROUND_ADAPTIVE_FLOOR_PEAK: u32 = 2_500_000;

/// Completely occluded window preview mean bitrate at 1080p.
pub const OCCLUDED_REFERENCE_MEAN_BITRATE: u64 = 300_000;
/// Completely occluded window preview peak bitrate at 1080p.
pub const OCCLUDED_REFERENCE_PEAK_BITRATE: u64 = 600_000;
/// Minimum occluded mean bitrate.
pub const OCCLUDED_MIN_MEAN_BITRATE: u32 = 250_000;
/// Maximum occluded mean bitrate.
pub const OCCLUDED_MAX_MEAN_BITRATE: u32 = 450_000;
/// Minimum occluded peak bitrate.
pub const OCCLUDED_MIN_PEAK_BITRATE: u32 = 450_000;
/// Maximum occluded peak bitrate.
pub const OCCLUDED_MAX_PEAK_BITRATE: u32 = 800_000;
/// Adaptive floor for occluded mean bitrate.
pub const OCCLUDED_ADAPTIVE_FLOOR_MEAN: u32 = 200_000;
/// Adaptive floor for occluded peak bitrate.
pub const OCCLUDED_ADAPTIVE_FLOOR_PEAK: u32 = 350_000;

/// Lowest adaptive bitrate scale percentage allowed by congestion control.
pub const MIN_RATE_SCALE_PCT: u8 = 15;
/// Hardware NVENC HEVC rejects surfaces smaller than ~144 px on either axis;
/// tiny popups and tray menus fall back seamlessly to hardware H.264.
pub const MIN_HEVC_DIMENSION: u32 = 160;
/// HEVC keeps thin high-DPI colored text noticeably sharper than H.264 while
/// still cutting ~15% off peak bandwidth at 85% of the H.264 bitrate target.
pub const HEVC_BITRATE_PCT: u64 = 85;

/// Active attachment in-flight frame pipeline ceiling.
pub const ACTIVE_MAX_IN_FLIGHT: u8 = anyremote_session::media::MAX_ACTIVE_VIDEO_IN_FLIGHT;
/// Parked/occluded attachment in-flight frame pipeline ceiling.
pub const BACKGROUND_MAX_IN_FLIGHT: u8 = 1;

/// Sustained real wire bandwidth budget for a visible unfocused (`Background`)
/// window (`3.6 Mbps` = `450 KB/s`). Low-change or low-FPS background windows
/// stay well under this budget and encode with Active-grade CBR headroom + low
/// QP so text and UI updates are immediately crisp; sustained heavy background
/// video drains the bucket and steps down to the `Background` CBR cap.
pub const BACKGROUND_BANDWIDTH_BYTES_PER_SEC: u64 = 450_000;
/// Floor for the background bandwidth budget under severe congestion (~0.96 Mbps).
pub const BACKGROUND_BANDWIDTH_FLOOR_BYTES_PER_SEC: u64 = 120_000;
/// Burst allowance (1.0 s of sustained budget) so an initial HD IDR and short
/// UI updates never throttle.
pub const BACKGROUND_BANDWIDTH_BURST_BYTES: f64 = 450_000.0;
const BACKGROUND_HD_LOW_WATER_BYTES: f64 = 90_000.0;
const BACKGROUND_HD_HIGH_WATER_BYTES: f64 = 270_000.0;

/// Sustained real wire bandwidth budget for a completely covered (`Occluded`)
/// window (`0.96 Mbps` = `120 KB/s` at <= 2 FPS). Static or low-change hidden
/// windows (e.g. a maximized terminal/IDE/chat behind Chrome with a blinking
/// cursor or occasional messages) consume ~8–40 KB/s and stay 100% razor-sharp
/// HD so switching back shows a crisp frame immediately at 0 ms; heavy occluded
/// video drains the burst in ~1.5 s and steps down to the ultra-low 382 kbps cap.
pub const OCCLUDED_BANDWIDTH_BYTES_PER_SEC: u64 = 120_000;
/// Floor for the occluded bandwidth budget under congestion (~240 kbps).
pub const OCCLUDED_BANDWIDTH_FLOOR_BYTES_PER_SEC: u64 = 30_000;
/// Burst allowance so a single hidden redraw stays HD while continuous hidden
/// video throttles quickly.
pub const OCCLUDED_BANDWIDTH_BURST_BYTES: f64 = 260_000.0;
const OCCLUDED_HD_LOW_WATER_BYTES: f64 = 40_000.0;
const OCCLUDED_HD_HIGH_WATER_BYTES: f64 = 160_000.0;

/// Adaptive rate-scale floor below which background/occluded windows yield all
/// headroom to the active window rather than encoding HD frames.
pub const BACKGROUND_HD_MIN_RATE_SCALE_PCT: u8 = 60;

/// Token-bucket real-bandwidth limiter for `Background` and `Occluded` streams.
#[derive(Debug, Clone)]
pub struct BackgroundBandwidthBudget {
    tier: VideoTier,
    tokens: f64,
    last_refill: Instant,
    hd_allowed: bool,
}

impl Default for BackgroundBandwidthBudget {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl BackgroundBandwidthBudget {
    /// Creates a full-burst background bandwidth budget anchored at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            tier: VideoTier::Background,
            tokens: BACKGROUND_BANDWIDTH_BURST_BYTES,
            last_refill: now,
            hd_allowed: true,
        }
    }

    fn params(tier: VideoTier) -> (u64, u64, f64, f64, f64) {
        match tier {
            VideoTier::Occluded => (
                OCCLUDED_BANDWIDTH_BYTES_PER_SEC,
                OCCLUDED_BANDWIDTH_FLOOR_BYTES_PER_SEC,
                OCCLUDED_BANDWIDTH_BURST_BYTES,
                OCCLUDED_HD_LOW_WATER_BYTES,
                OCCLUDED_HD_HIGH_WATER_BYTES,
            ),
            VideoTier::Background | VideoTier::Active => (
                BACKGROUND_BANDWIDTH_BYTES_PER_SEC,
                BACKGROUND_BANDWIDTH_FLOOR_BYTES_PER_SEC,
                BACKGROUND_BANDWIDTH_BURST_BYTES,
                BACKGROUND_HD_LOW_WATER_BYTES,
                BACKGROUND_HD_HIGH_WATER_BYTES,
            ),
        }
    }

    /// Update the active policy tier (`Background` vs `Occluded`), clamping
    /// existing token headroom cleanly without wiping HD status for low-change
    /// transitions.
    pub fn set_tier(&mut self, tier: VideoTier, now: Instant) {
        if self.tier == tier {
            return;
        }
        let (_, _, burst, _, high_water) = Self::params(tier);
        if tier == VideoTier::Active || self.tier == VideoTier::Active {
            self.tokens = burst;
            self.hd_allowed = true;
        } else {
            self.tokens = self.tokens.min(burst);
            if !self.hd_allowed && self.tokens >= high_water {
                self.hd_allowed = true;
            }
        }
        self.tier = tier;
        self.last_refill = now;
    }

    fn refill(&mut self, now: Instant, rate_scale_pct: u8) {
        let (rate, floor, burst, _, high_water) = Self::params(self.tier);
        let dt = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if dt <= 0.0 {
            return;
        }
        self.last_refill = now;
        let scaled_bps =
            ((rate.saturating_mul(u64::from(rate_scale_pct.clamp(MIN_RATE_SCALE_PCT, 100)))) / 100)
                .max(floor);
        self.tokens = (self.tokens + dt * scaled_bps as f64).min(burst);
        if !self.hd_allowed && self.tokens >= high_water {
            self.hd_allowed = true;
        }
    }

    /// Whether the next `Background`/`Occluded` frame should encode with
    /// Active-grade CBR headroom and crisp QP instead of throttled CBR.
    pub fn hd_allowed(&mut self, now: Instant, rate_scale_pct: u8) -> bool {
        self.refill(now, rate_scale_pct);
        self.hd_allowed && rate_scale_pct >= BACKGROUND_HD_MIN_RATE_SCALE_PCT
    }

    /// Charge actual encoded bytes of a completed non-active frame. Returns
    /// `true` on the rising edge when the budget refills back into HD mode.
    pub fn record_frame(&mut self, encoded_bytes: usize, now: Instant, rate_scale_pct: u8) -> bool {
        let (_, _, _, low_water, _) = Self::params(self.tier);
        let was_hd = self.hd_allowed;
        self.refill(now, rate_scale_pct);
        self.tokens = (self.tokens - encoded_bytes as f64).max(0.0);
        if self.hd_allowed && self.tokens < low_water {
            self.hd_allowed = false;
        }
        !was_hd && self.hd_allowed
    }

    /// Resets the bucket to full burst headroom and HD mode for the given tier.
    pub fn reset(&mut self, tier: VideoTier, now: Instant) {
        let (_, _, burst, _, _) = Self::params(tier);
        self.tier = tier;
        self.tokens = burst;
        self.last_refill = now;
        self.hd_allowed = true;
    }
}

/// Choose WGC's `MinUpdateInterval` producer cap (`max_fps`) for an active
/// capture given its display's refresh rate in Hz.
///
/// - `1..=70 Hz` (including 58–66 Hz `LoopbackRdp` virtual displays with
///   `DWMFRAMEINTERVAL=15..=17` and 60 Hz monitors): return `0` (unlimited) so
///   WGC delivers every DWM VBlank with zero `MinUpdateInterval` aliasing skips.
/// - `71..=130 Hz` (e.g., 120 Hz): return `90` (`11.11 ms`, centered between
///   1 VBlank `8.33 ms` and 2 VBlanks `16.67 ms`) for clean 60 FPS with >5.5 ms
///   of DWM phase-jitter headroom.
/// - `> 130 Hz` or unknown (e.g., 144/165/240 Hz): return `74` (`13.51 ms`,
///   above 3 VBlanks at 240 Hz and below 4 VBlanks).
pub const fn active_wgc_max_fps_for_refresh(refresh_hz: Option<u32>) -> u16 {
    match refresh_hz {
        Some(1..=70) => 0,
        Some(71..=130) => 90,
        _ => 74,
    }
}

/// Host-side video capture/encode quality tier for a mapped window attachment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoTier {
    /// Focused / active view (or drag-boosted sibling): full 60 FPS & high bitrate.
    #[default]
    Active,
    /// Unfocused but visible view on the client desktop: 12 FPS & moderate bitrate.
    Background,
    /// Completely occluded (or minimized) on the client desktop: ultra-low 2 FPS
    /// and minimal bitrate so live thumbnails stay fresh at negligible cost.
    Occluded,
}

/// Compute target `(mean_bps, peak_bps)` for a surface size, quality tier,
/// bitstream codec, and adaptive congestion scale percentage.
pub fn bitrate_for_size_codec_scaled(
    size: [u32; 2],
    tier: VideoTier,
    codec: VideoCodec,
    scale_pct: u8,
) -> (u32, u32) {
    let (ref_mean, ref_peak, min_mean, max_mean, min_peak, max_peak, floor_mean, floor_peak) =
        match tier {
            VideoTier::Active => (
                ACTIVE_REFERENCE_MEAN_BITRATE,
                ACTIVE_REFERENCE_PEAK_BITRATE,
                ACTIVE_MIN_MEAN_BITRATE,
                ACTIVE_MAX_MEAN_BITRATE,
                ACTIVE_MIN_PEAK_BITRATE,
                ACTIVE_MAX_PEAK_BITRATE,
                ACTIVE_ADAPTIVE_FLOOR_MEAN,
                ACTIVE_ADAPTIVE_FLOOR_PEAK,
            ),
            VideoTier::Background => (
                BACKGROUND_REFERENCE_MEAN_BITRATE,
                BACKGROUND_REFERENCE_PEAK_BITRATE,
                BACKGROUND_MIN_MEAN_BITRATE,
                BACKGROUND_MAX_MEAN_BITRATE,
                BACKGROUND_MIN_PEAK_BITRATE,
                BACKGROUND_MAX_PEAK_BITRATE,
                BACKGROUND_ADAPTIVE_FLOOR_MEAN,
                BACKGROUND_ADAPTIVE_FLOOR_PEAK,
            ),
            VideoTier::Occluded => (
                OCCLUDED_REFERENCE_MEAN_BITRATE,
                OCCLUDED_REFERENCE_PEAK_BITRATE,
                OCCLUDED_MIN_MEAN_BITRATE,
                OCCLUDED_MAX_MEAN_BITRATE,
                OCCLUDED_MIN_PEAK_BITRATE,
                OCCLUDED_MAX_PEAK_BITRATE,
                OCCLUDED_ADAPTIVE_FLOOR_MEAN,
                OCCLUDED_ADAPTIVE_FLOOR_PEAK,
            ),
        };
    let pixels = u64::from(size[0]).saturating_mul(u64::from(size[1]));
    let base_mean = pixels
        .saturating_mul(ref_mean)
        .div_ceil(REFERENCE_PIXELS)
        .clamp(u64::from(min_mean), u64::from(max_mean));
    let base_peak = pixels
        .saturating_mul(ref_peak)
        .div_ceil(REFERENCE_PIXELS)
        .clamp(u64::from(min_peak), u64::from(max_peak))
        .max(base_mean);
    let codec_pct = match codec {
        VideoCodec::H264 => 100,
        VideoCodec::Hevc => HEVC_BITRATE_PCT,
    };
    let scale = u64::from(scale_pct.clamp(MIN_RATE_SCALE_PCT, 100));
    let mean = base_mean
        .saturating_mul(codec_pct)
        .div_ceil(100)
        .saturating_mul(scale)
        .div_ceil(100)
        .max(
            u64::from(floor_mean)
                .saturating_mul(codec_pct)
                .div_ceil(100),
        ) as u32;
    let peak = base_peak
        .saturating_mul(codec_pct)
        .div_ceil(100)
        .saturating_mul(scale)
        .div_ceil(100)
        .max(
            u64::from(floor_peak)
                .saturating_mul(codec_pct)
                .div_ceil(100),
        )
        .max(u64::from(mean)) as u32;
    (mean, peak)
}

/// Bound in-flight video frames dynamically by quality tier and congestion state.
/// Keeps focused views pipelined (3-5 frames) so moderate RTTs (20-60 ms) never
/// starve to 15-30 fps while still trimming queue pressure under severe congestion.
pub fn in_flight_limit(tier: VideoTier, rate_scale_pct: u8) -> u8 {
    match tier {
        VideoTier::Background | VideoTier::Occluded => BACKGROUND_MAX_IN_FLIGHT,
        VideoTier::Active if rate_scale_pct < 35 => 3,
        VideoTier::Active if rate_scale_pct < 60 => 4,
        VideoTier::Active => ACTIVE_MAX_IN_FLIGHT,
    }
}

/// Compute the per-frame transmission deadline for video frames.
///
/// Must absorb routine Wi-Fi contention/scan spikes (20-120 ms), 1-2 RTT QUIC
/// loss recovery, and up to `ACTIVE_MAX_IN_FLIGHT` pipelined frames without
/// triggering stream-reset IDR death spirals, while still bounding recovery on
/// genuine peer stalls.
pub fn video_frame_timeout(rtt_ms: u64, keyframe: bool) -> Duration {
    let timeout_ms = if keyframe {
        rtt_ms.saturating_mul(20).clamp(1_800, 3_000)
    } else {
        rtt_ms.saturating_mul(16).clamp(1_200, 2_500)
    };
    Duration::from_millis(timeout_ms)
}

/// Minimum wait age before an incoming keyframe supersedes a stalled persistent
/// `ARV2` video epoch onto a fresh stream.
pub const STALLED_EPOCH_SUPERSEDE_AGE: Duration = Duration::from_millis(800);
/// Forward-progress grace granted to the next pipelined `ARV2` frame when the
/// preceding frame is acknowledged cleanly by the client.
pub const ACK_PROGRESS_GRACE: Duration = Duration::from_millis(600);
/// Hard upper bound on any single pipelined `ARV2` frame's lifetime, including
/// forward-progress grace extensions.
pub const MAX_PIPELINED_FRAME_AGE: Duration = Duration::from_millis(2_500);

struct PendingFrame {
    mapping_id: u64,
    enqueued_at: Instant,
    deadline: Instant,
}

/// Result of matching a reverse `ARV2` acknowledgement against the FIFO queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckMatch {
    /// Head frame matched and was popped; any next frame received bounded progress grace.
    Delivered,
    /// Reverse ACK did not match the expected head `mapping_id`.
    Mismatch {
        /// The `mapping_id` expected at the head of the FIFO queue.
        expected: u64,
    },
    /// Reverse ACK arrived with no in-flight frames tracked.
    Empty,
}

/// FIFO in-flight deadline tracker for a persistent `ARV2` video stream.
#[derive(Default)]
pub struct PendingVideoQueue {
    frames: VecDeque<PendingFrame>,
}

impl PendingVideoQueue {
    /// Record an in-flight frame with its enqueue time and initial delivery deadline.
    pub fn push(&mut self, mapping_id: u64, enqueued_at: Instant, deadline: Instant) {
        self.frames.push_back(PendingFrame {
            mapping_id,
            enqueued_at,
            deadline,
        });
    }

    /// True when no frames are awaiting acknowledgement.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Number of frames currently awaiting acknowledgement.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Earliest deadline at the head of the FIFO stream, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.frames.front().map(|frame| frame.deadline)
    }

    /// True when the oldest unacknowledged frame has waited at least
    /// [`STALLED_EPOCH_SUPERSEDE_AGE`] so an incoming keyframe should supersede it.
    pub fn should_supersede_for_keyframe(&self, now: Instant) -> bool {
        self.frames.front().is_some_and(|oldest| {
            now.saturating_duration_since(oldest.enqueued_at) >= STALLED_EPOCH_SUPERSEDE_AGE
        })
    }

    /// Consume a reverse `mapping_id` acknowledgement and grant bounded
    /// forward-progress grace to the next queued frame on match. Leaves the
    /// head frame intact on [`AckMatch::Mismatch`] so a stream reset drains
    /// and credits every in-flight frame without leaking pipeline slots.
    pub fn on_ack(&mut self, mapping_id: u64, now: Instant) -> AckMatch {
        match self.frames.front() {
            Some(frame) if frame.mapping_id == mapping_id => {
                self.frames.pop_front();
                // Live client ACK proves the persistent stream is draining; give
                // the next pipelined frame bounded forward-progress grace so a
                // transient Wi-Fi hiccup never triggers a mid-drain stream reset.
                if let Some(next) = self.frames.front_mut() {
                    let max_deadline = next.enqueued_at + MAX_PIPELINED_FRAME_AGE;
                    let extended = (now + ACK_PROGRESS_GRACE).min(max_deadline);
                    if extended > next.deadline {
                        next.deadline = extended;
                    }
                }
                AckMatch::Delivered
            }
            Some(frame) => AckMatch::Mismatch {
                expected: frame.mapping_id,
            },
            None => AckMatch::Empty,
        }
    }

    /// Clear all queued frames and return how many were drained.
    pub fn drain_count(&mut self) -> usize {
        let count = self.frames.len();
        self.frames.clear();
        count
    }
}

/// Lightweight AIMD bitrate scaler driven by QUIC path telemetry (`rtt`,
/// `cwnd`, queueing delay over drift-protected `min_rtt`, packet loss ratio,
/// congestion events, and delivery deadline expirations).
pub struct AdaptiveRateController {
    /// Current target bitrate percentage (`MIN_RATE_SCALE_PCT..=100`).
    pub scale_pct: u8,
    last_sample: Instant,
    last_change: Instant,
    last_failure_backoff: Option<Instant>,
    recovery_holdoff_until: Option<Instant>,
    /// Drift-protected minimum observed RTT baseline in milliseconds.
    pub min_rtt_ms: Option<u64>,
    min_rtt_updated: Instant,
    /// Most recent observed queueing delay (`rtt - min_rtt`) in milliseconds.
    pub last_qdelay_ms: u64,
    high_rtt_streak: u8,
    high_delay_streak: u8,
    loss_or_cwnd_streak: u8,
    cwnd_cap_streak: u8,
    prev_sent: u64,
    prev_lost: u64,
    prev_cong: u64,
    initialized: bool,
}

impl AdaptiveRateController {
    /// Minimum sampling interval between QUIC path evaluations.
    pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
    /// Reset congestion streaks across quiet gaps so unrelated bursts never combine.
    const IDLE_GAP_RESET: Duration = Duration::from_millis(1_000);
    const INCREASE_COOLDOWN: Duration = Duration::from_millis(1_000);
    const RECOVERY_HOLDOFF: Duration = Duration::from_secs(3);
    /// Deduplicate cascaded cancellations when a single persistent ARV2 stream
    /// reset drops all pipelined in-flight frames together.
    const FAILURE_BACKOFF_COOLDOWN: Duration = Duration::from_millis(400);
    const MIN_RTT_WINDOW: Duration = Duration::from_secs(60);
    const HIGH_RTT_MS: u64 = 200;
    const CLEAN_RTT_MS: u64 = 120;
    const DELAY_STREAK_LIMIT: u8 = 3;
    const CWND_CAP_STREAK_LIMIT: u8 = 3;
    /// Minimum packet volume & rate (~1.4 Mbps at 1230 B/pkt) required before
    /// treating elevated RTT/qdelay as self-induced video congestion rather
    /// than idle Wi-Fi power-save sleep.
    const ACTIVE_LOAD_MIN_PACKETS: u64 = 35;
    const ACTIVE_LOAD_MIN_PPS: u64 = 140;
    const CWND_CAP_MIN_QDELAY_MS: u64 = 15;

    /// Create a fresh controller initialized at 100% scale.
    /// Creates a full-burst background bandwidth budget anchored at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            scale_pct: 100,
            last_sample: now,
            last_change: now,
            last_failure_backoff: None,
            recovery_holdoff_until: None,
            min_rtt_ms: None,
            min_rtt_updated: now,
            last_qdelay_ms: 0,
            high_rtt_streak: 0,
            high_delay_streak: 0,
            loss_or_cwnd_streak: 0,
            cwnd_cap_streak: 0,
            prev_sent: 0,
            prev_lost: 0,
            prev_cong: 0,
            initialized: false,
        }
    }

    /// Seed the empty-pipe `min_rtt_ms` baseline from the post-handshake QUIC
    /// RTT before the first large IDR frame inflates queue delay.
    pub fn seed_min_rtt(&mut self, rtt_ms: u64, now: Instant) {
        if rtt_ms > 0 && self.min_rtt_ms.is_none_or(|prev| rtt_ms < prev) {
            self.min_rtt_ms = Some(rtt_ms);
            self.min_rtt_updated = now;
        }
    }

    fn warn_qdelay_ms(min_rtt_ms: u64) -> u64 {
        min_rtt_ms
            .max(8)
            .saturating_mul(2)
            .saturating_add(24)
            .clamp(40, 75)
    }

    fn clean_qdelay_ms(min_rtt_ms: u64) -> u64 {
        min_rtt_ms.max(8).saturating_add(16).clamp(24, 42)
    }

    fn cwnd_capacity_bps(cwnd_bytes: u64, rtt_ms: u64) -> u64 {
        if cwnd_bytes == 0 {
            return u64::from(ACTIVE_MAX_MEAN_BITRATE);
        }
        cwnd_bytes.saturating_mul(8_000) / rtt_ms.max(5)
    }

    /// True when the next telemetry sample should be fed.
    pub fn is_sample_due(&self, now: Instant) -> bool {
        !self.initialized
            || now.saturating_duration_since(self.last_sample) >= Self::SAMPLE_INTERVAL
    }

    fn cwnd_backoff_cap_pct(cwnd_bytes: u64, rtt_ms: u64) -> u8 {
        if cwnd_bytes == 0 {
            return 100;
        }
        let rtt = rtt_ms.max(5);
        let target_bps = cwnd_bytes.saturating_mul(6_000) / rtt;
        let reference = u64::from(ACTIVE_MAX_MEAN_BITRATE);
        let pct = target_bps.saturating_mul(100) / reference;
        pct.clamp(u64::from(MIN_RATE_SCALE_PCT), 100) as u8
    }

    fn clear_streaks(&mut self) {
        self.high_rtt_streak = 0;
        self.high_delay_streak = 0;
        self.loss_or_cwnd_streak = 0;
        self.cwnd_cap_streak = 0;
    }

    /// Record a video transmission deadline expiration or stream reset.
    /// Cascaded failures from the same stream reset within `400 ms` are
    /// deduplicated into a single `-25%` backoff step.
    pub fn on_delivery_failure(&mut self, now: Instant) -> Option<u8> {
        if self.last_failure_backoff.is_some_and(|prev| {
            now.saturating_duration_since(prev) < Self::FAILURE_BACKOFF_COOLDOWN
        }) {
            return None;
        }
        self.last_sample = now;
        self.clear_streaks();
        self.recovery_holdoff_until = Some(now + Self::RECOVERY_HOLDOFF);
        self.last_failure_backoff = Some(now);
        let next = ((u32::from(self.scale_pct) * 3) / 4).max(u32::from(MIN_RATE_SCALE_PCT)) as u8;
        if next != self.scale_pct {
            self.scale_pct = next;
            self.last_change = now;
            Some(next)
        } else {
            None
        }
    }

    /// Update rate scale from a QUIC path stats snapshot.
    pub fn sample(
        &mut self,
        now: Instant,
        rtt_ms: u64,
        cwnd_bytes: u64,
        sent_packets: u64,
        lost_packets: u64,
        congestion_events: u64,
    ) -> Option<u8> {
        if !self.initialized {
            self.initialized = true;
            self.last_sample = now;
            self.last_change = now;
            let seeded = match self.min_rtt_ms {
                Some(prev) if prev < rtt_ms => prev,
                _ => {
                    self.min_rtt_ms = Some(rtt_ms);
                    self.min_rtt_updated = now;
                    rtt_ms
                }
            };
            self.last_qdelay_ms = rtt_ms.saturating_sub(seeded);
            self.prev_sent = sent_packets;
            self.prev_lost = lost_packets;
            self.prev_cong = congestion_events;
            return None;
        }

        let elapsed = now.saturating_duration_since(self.last_sample);
        if elapsed < Self::SAMPLE_INTERVAL {
            return None;
        }
        if elapsed >= Self::IDLE_GAP_RESET {
            self.clear_streaks();
        }

        let delta_sent = sent_packets.saturating_sub(self.prev_sent);
        let delta_lost = lost_packets.saturating_sub(self.prev_lost);
        let delta_cong = congestion_events.saturating_sub(self.prev_cong);
        self.last_sample = now;
        self.prev_sent = sent_packets;
        self.prev_lost = lost_packets;
        self.prev_cong = congestion_events;

        let elapsed_ms = elapsed.as_millis().max(1) as u64;
        let sent_pps = delta_sent.saturating_mul(1_000) / elapsed_ms;
        let active_load =
            delta_sent >= Self::ACTIVE_LOAD_MIN_PACKETS && sent_pps >= Self::ACTIVE_LOAD_MIN_PPS;

        let clean_for_baseline = delta_lost == 0 && delta_cong == 0 && rtt_ms <= Self::CLEAN_RTT_MS;
        let min_rtt = match self.min_rtt_ms {
            Some(prev) if rtt_ms < prev => {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
            Some(_)
                if now.saturating_duration_since(self.min_rtt_updated) >= Self::MIN_RTT_WINDOW
                    && clean_for_baseline =>
            {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
            Some(prev) => prev,
            None => {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
        };

        let queue_delay_ms = rtt_ms.saturating_sub(min_rtt);
        self.last_qdelay_ms = queue_delay_ms;
        let warn_qdelay = Self::warn_qdelay_ms(min_rtt);
        let clean_qdelay = Self::clean_qdelay_ms(min_rtt);
        let cwnd_bps = Self::cwnd_capacity_bps(cwnd_bytes, rtt_ms);
        let active_target_bps =
            u64::from(ACTIVE_MAX_MEAN_BITRATE).saturating_mul(u64::from(self.scale_pct)) / 100;

        if active_load && rtt_ms >= Self::HIGH_RTT_MS {
            self.high_rtt_streak = self.high_rtt_streak.saturating_add(1);
        } else {
            self.high_rtt_streak = 0;
        }
        if active_load && queue_delay_ms >= warn_qdelay {
            self.high_delay_streak = self.high_delay_streak.saturating_add(1);
        } else {
            self.high_delay_streak = 0;
        }

        // Gate congestion backoff on active sending load so idle Wi-Fi power-save
        // RTT inflation never crushes bitrate, while requiring sustained streaks
        // (500-750 ms) so routine Wi-Fi contention spikes pass untouched. Severe
        // >= 10% packet loss (e.g. 5G cellular policer even at low scaled bitrate)
        // is also tracked at moderate packet volume so scale cannot snap to 100%.
        let severe_loss = delta_sent >= 20
            && delta_lost >= 8
            && delta_lost.saturating_mul(100) >= delta_sent * 10;
        let high_loss =
            severe_loss || (active_load && delta_lost.saturating_mul(100) >= delta_sent * 4);
        let low_cwnd_loss = active_load
            && delta_cong >= 1
            && queue_delay_ms >= clean_qdelay
            && cwnd_bps < active_target_bps;
        if high_loss || low_cwnd_loss {
            self.loss_or_cwnd_streak = self.loss_or_cwnd_streak.saturating_add(1);
        } else {
            self.loss_or_cwnd_streak = 0;
        }

        // Cooperate with RealtimeMediaController's delay-gradient cwnd drain on
        // zero-loss airtime-capped links: when transport pacing capacity stays
        // below our encoder target alongside measurable queue delay, trim video
        // bitrate to match the pipe rather than saturating in-flight frames.
        let cwnd_capped = active_load
            && queue_delay_ms >= Self::CWND_CAP_MIN_QDELAY_MS
            && cwnd_bps < active_target_bps.saturating_mul(80) / 100;
        if cwnd_capped {
            self.cwnd_cap_streak = self.cwnd_cap_streak.saturating_add(1);
        } else {
            self.cwnd_cap_streak = 0;
        }

        let loss_congested = self.loss_or_cwnd_streak >= 2;
        let congested = loss_congested
            || self.high_rtt_streak >= 2
            || self.high_delay_streak >= Self::DELAY_STREAK_LIMIT
            || self.cwnd_cap_streak >= Self::CWND_CAP_STREAK_LIMIT;
        let holdoff_elapsed = self.recovery_holdoff_until.is_none_or(|until| now >= until);
        let can_recover_bandwidth =
            cwnd_bps >= active_target_bps || (!active_load && cwnd_bytes >= 64 * 1024);

        let next = if congested {
            if loss_congested {
                // Prevent rapid 15% <-> 100% bitrate yo-yoing on policed 5G/WAN links.
                self.recovery_holdoff_until = Some(now + Duration::from_secs(2));
            }
            self.clear_streaks();
            let stepped =
                ((u32::from(self.scale_pct) * 3) / 4).max(u32::from(MIN_RATE_SCALE_PCT)) as u8;
            // Never let a transient cwnd sample cliff-drop scale from
            // 100% -> 15% in one step; bound cwnd cap to at most a 50% step.
            let floor_step =
                (u32::from(self.scale_pct) / 2).max(u32::from(MIN_RATE_SCALE_PCT)) as u8;
            stepped.min(Self::cwnd_backoff_cap_pct(cwnd_bytes, rtt_ms).max(floor_step))
        } else if !high_loss
            && can_recover_bandwidth
            && rtt_ms <= Self::CLEAN_RTT_MS
            && queue_delay_ms < clean_qdelay
            && holdoff_elapsed
            && now.saturating_duration_since(self.last_change) >= Self::INCREASE_COOLDOWN
        {
            self.scale_pct.saturating_add(10).min(100)
        } else {
            self.scale_pct
        };

        if next != self.scale_pct {
            self.scale_pct = next;
            self.last_change = now;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_wifi_power_save_never_triggers_backoff() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        rate.seed_min_rtt(5, t0);
        assert_eq!(rate.sample(t0, 6, 192 * 1024, 100, 0, 0), None);

        // Reproduce Surface ARM64 idle Wi-Fi power-save from run-1798316478412:
        // ~0.03-0.4 Mbps (2-15 packets per 250 ms) while Wi-Fi TIM sleep keeps
        // RTT at 24-40 ms (qd = 19-35 ms) with occasional 32 KiB cwnd dips.
        let mut sent = 100u64;
        for step in 1..=120u64 {
            let now = t0 + Duration::from_millis(step * 250);
            sent += 4; // ~16 pkt/s (~0.16 Mbps idle)
            let rtt = if step % 5 == 0 { 42 } else { 26 };
            let cwnd = if step % 3 == 0 { 48 * 1024 } else { 192 * 1024 };
            assert_eq!(
                rate.sample(now, rtt, cwnd, sent, 0, 0),
                None,
                "idle Wi-Fi power-save must never back off at step {step}"
            );
        }
        assert_eq!(rate.scale_pct, 100);
    }

    #[test]
    fn routine_wifi_jitter_bursts_do_not_reduce_bitrate() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        rate.seed_min_rtt(5, t0);
        assert_eq!(rate.sample(t0, 8, 192 * 1024, 100, 0, 0), None);

        // Active 60 FPS scroll (~500 pkt/s = 125 packets per 250 ms) over a
        // healthy 5 ms Wi-Fi link with periodic 25-55 ms contention spikes
        // lasting 250-500 ms and healthy 192 KiB cwnd.
        let mut sent = 100u64;
        for step in 1..=60u64 {
            let now = t0 + Duration::from_millis(step * 250);
            sent += 125;
            let rtt = match step % 8 {
                2 => 38,
                3 => 55,
                6 => 32,
                _ => 11,
            };
            assert_eq!(
                rate.sample(now, rtt, 192 * 1024, sent, 0, 0),
                None,
                "routine Wi-Fi jitter burst must not reduce bitrate at step {step}"
            );
        }
        assert_eq!(rate.scale_pct, 100);
    }

    #[test]
    fn sustained_airtime_cap_zero_loss_backs_off_to_match_pipe() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        rate.seed_min_rtt(6, t0);
        assert_eq!(rate.sample(t0, 6, 192 * 1024, 100, 0, 0), None);

        // Zero-loss 15 Mbps airtime-capped Wi-Fi: RealtimeMediaController
        // drained cwnd to 48 KiB, holding RTT at 28 ms (qd = 22 ms, ~13.7 Mbps
        // capacity) while active video pushes 350 pkt/s.
        let mut sent = 100u64;
        let mut backoffs = 0u32;
        for step in 1..=20u64 {
            let now = t0 + Duration::from_millis(step * 250);
            sent += 90;
            if let Some(next) = rate.sample(now, 28, 48 * 1024, sent, 0, 0)
                && next < 100
            {
                backoffs += 1;
            }
        }
        assert!(
            backoffs >= 1,
            "sustained airtime cap must scale down encoder bitrate"
        );
        assert!(
            (35..=65).contains(&rate.scale_pct),
            "15 Mbps airtime cap should stabilize near ~14 Mbps (35-65%), got {}%",
            rate.scale_pct
        );
    }

    #[test]
    fn idle_gap_resets_stale_delay_streaks() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        assert_eq!(rate.sample(t0, 8, 192 * 1024, 100, 0, 0), None);
        // Two high-delay samples (below DELAY_STREAK_LIMIT=3), then a 2 s idle gap.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(250), 65, 192 * 1024, 220, 0, 0),
            None
        );
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(500), 65, 192 * 1024, 340, 0, 0),
            None
        );
        // After a 2 s idle gap, a single high-delay sample must start a fresh streak.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(2_500), 65, 192 * 1024, 700, 0, 0),
            None
        );
        assert_eq!(rate.scale_pct, 100);
    }

    #[test]
    fn video_frame_timeout_scales_cleanly_across_lan_wifi_and_wan() {
        assert_eq!(video_frame_timeout(5, false), Duration::from_millis(1_200));
        assert_eq!(video_frame_timeout(5, true), Duration::from_millis(1_800));
        assert_eq!(video_frame_timeout(50, false), Duration::from_millis(1_200));
        assert_eq!(video_frame_timeout(50, true), Duration::from_millis(1_800));
        assert_eq!(
            video_frame_timeout(120, false),
            Duration::from_millis(1_920)
        );
        assert_eq!(video_frame_timeout(120, true), Duration::from_millis(2_400));
        assert_eq!(
            video_frame_timeout(300, false),
            Duration::from_millis(2_500)
        );
        assert_eq!(video_frame_timeout(300, true), Duration::from_millis(3_000));
    }

    #[test]
    fn pending_video_queue_grants_bounded_progress_grace_and_supersedes_true_stalls() {
        let t0 = Instant::now();
        let mut queue = PendingVideoQueue::default();
        for i in 0..5u64 {
            let enq = t0 + Duration::from_millis(i * 17);
            queue.push(100 + i, enq, enq + video_frame_timeout(12, i == 0));
        }
        assert_eq!(queue.len(), 5);
        assert!(!queue.should_supersede_for_keyframe(t0 + Duration::from_millis(250)));
        assert!(queue.should_supersede_for_keyframe(t0 + STALLED_EPOCH_SUPERSEDE_AGE));

        let ack_time = t0 + Duration::from_millis(1_100);
        assert_eq!(queue.on_ack(100, ack_time), AckMatch::Delivered);
        let next_dl = queue.next_deadline().expect("frame 101 pending");
        assert!(next_dl >= ack_time + ACK_PROGRESS_GRACE);
        assert!(next_dl <= t0 + Duration::from_millis(17) + MAX_PIPELINED_FRAME_AGE);
        assert_eq!(
            queue.on_ack(999, ack_time + Duration::from_millis(10)),
            AckMatch::Mismatch { expected: 101 }
        );
        // Mismatch must leave the head frame queued so stream reset credits all N frames.
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.drain_count(), 4);
        assert!(queue.is_empty());
    }

    #[test]
    fn active_wgc_max_fps_matches_display_refresh_without_vblank_aliasing() {
        for hz in [50, 58, 59, 60, 65, 66, 70] {
            assert_eq!(
                active_wgc_max_fps_for_refresh(Some(hz)),
                0,
                "<=70 Hz display ({hz} Hz) must use unlimited WGC to avoid aliasing skips"
            );
        }
        for hz in [71, 75, 90, 120, 130] {
            assert_eq!(active_wgc_max_fps_for_refresh(Some(hz)), 90);
        }
        for hz in [144, 165, 240] {
            assert_eq!(active_wgc_max_fps_for_refresh(Some(hz)), 74);
        }
        assert_eq!(active_wgc_max_fps_for_refresh(None), 74);
        assert_eq!(active_wgc_max_fps_for_refresh(Some(0)), 74);
    }

    #[test]
    fn background_bandwidth_budget_keeps_low_change_hd_and_throttles_sustained_video() {
        let t0 = Instant::now();
        let mut budget = BackgroundBandwidthBudget::new(t0);

        // Initial HD IDR (~180 KB) + steady 2 FPS small text updates (~25 KB each = 50 KB/s)
        // stay well within the 450 KB/s real bandwidth budget -> HD stays enabled indefinitely.
        assert!(budget.hd_allowed(t0, 100));
        assert!(!budget.record_frame(180_000, t0, 100));
        for i in 1..=10 {
            let t = t0 + Duration::from_millis(i * 500);
            assert!(
                budget.hd_allowed(t, 100),
                "low-FPS tick {i} should remain HD"
            );
            assert!(!budget.record_frame(25_000, t, 100));
        }

        // Severe network congestion (<60% rate scale) immediately yields HD to active window.
        let t_cong = t0 + Duration::from_secs(6);
        assert!(!budget.hd_allowed(t_cong, 50));
        assert!(budget.hd_allowed(t_cong, 100));

        // Sustained heavy background video (12 FPS * 80 KB = 960 KB/s > 450 KB/s)
        // drains the burst bucket and trips hysteresis into throttled mode.
        let mut throttled = false;
        let mut t = t_cong;
        for _ in 0..12 {
            t += Duration::from_millis(83);
            let _ = budget.record_frame(80_000, t, 100);
            if !budget.hd_allowed(t, 100) {
                throttled = true;
                break;
            }
        }
        assert!(
            throttled,
            "heavy background video must throttle once bucket drains"
        );

        // Stopping motion for 700 ms refills past high-water and recovers HD cleanly.
        let t_idle = t + Duration::from_millis(700);
        assert!(budget.hd_allowed(t_idle, 100));

        // Completely occluded maximized window with low-change updates (2 FPS * 15 KB = 30 KB/s)
        // stays HD under the 120 KB/s occluded budget so switching back is immediately sharp,
        // while sustained heavy occluded video (2 FPS * 150 KB = 300 KB/s) throttles to 382 kbps.
        budget.reset(VideoTier::Occluded, t_idle);
        let mut t_occ = t_idle;
        for i in 1..=8 {
            t_occ += Duration::from_millis(500);
            assert!(
                budget.hd_allowed(t_occ, 100),
                "low-change occluded tick {i} should stay HD"
            );
            assert!(!budget.record_frame(15_000, t_occ, 100));
        }
        let mut occ_throttled = false;
        for _ in 0..6 {
            t_occ += Duration::from_millis(500);
            let _ = budget.record_frame(150_000, t_occ, 100);
            if !budget.hd_allowed(t_occ, 100) {
                occ_throttled = true;
                break;
            }
        }
        assert!(
            occ_throttled,
            "heavy occluded video must throttle down to occluded cap"
        );
    }

    #[test]
    fn policed_5g_loss_arms_holdoff_and_avoids_scale_yoyo() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        rate.seed_min_rtt(23, t0);
        assert_eq!(rate.sample(t0, 25, 24 * 1024, 100, 0, 0), None);

        // Two consecutive 250 ms windows with 25% policer loss at moderate
        // packet rate (30 pkts / 250 ms = 120 pps, below Wi-Fi ACTIVE_LOAD_MIN_PPS).
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(250), 28, 24 * 1024, 130, 8, 2),
            None
        );
        let backed_off = rate
            .sample(t0 + Duration::from_millis(500), 28, 24 * 1024, 160, 17, 4)
            .expect("sustained severe 5G loss must trigger backoff");
        assert!(backed_off < 100);

        // Clean sample 1 s later must stay held off (no immediate yo-yo).
        assert_eq!(
            rate.sample(
                t0 + Duration::from_millis(1_500),
                25,
                192 * 1024,
                175,
                17,
                4
            ),
            None
        );
        // After 2 s holdoff expires on a clean link, gradual +10% recovery resumes.
        assert_eq!(
            rate.sample(
                t0 + Duration::from_millis(2_600),
                25,
                192 * 1024,
                190,
                17,
                4
            ),
            Some((backed_off + 10).min(100))
        );
    }

    #[test]
    fn idle_rate_recovery_stays_bounded_while_cwnd_is_still_pinched() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        rate.seed_min_rtt(15, t0);
        assert_eq!(rate.sample(t0, 15, 192 * 1024, 100, 0, 0), None);

        let backed_off = rate
            .on_delivery_failure(t0 + Duration::from_millis(250))
            .expect("delivery failure must reduce scale");
        assert_eq!(backed_off, 75);

        // Even after holdoff expires with low idle traffic (~4 pkt/s) and clean RTT,
        // a pinched 16 KiB cwnd (< 64 KiB) must NOT prematurely ramp back to 100%.
        let mut sent = 100u64;
        for step in 1..=16u64 {
            let now = t0 + Duration::from_secs(4) + Duration::from_millis(step * 500);
            sent += 2;
            assert_eq!(
                rate.sample(now, 16, 16 * 1024, sent, 0, 0),
                None,
                "pinched cwnd during idle must hold backed-off rate at step {step}"
            );
        }
        assert_eq!(rate.scale_pct, 75);

        // Once cwnd recovers to >= 64 KiB on a clean link, idle recovery resumes cleanly.
        let recovered = rate.sample(t0 + Duration::from_secs(14), 16, 64 * 1024, sent + 2, 0, 0);
        assert_eq!(recovered, Some(85));
    }
}
