//! Shared host media rate-control, bitrate-scaling, and pipelining policy.
//!
//! Exposed as a library module from `anyremote-windows-host` so both the
//! production host binary and the automated network/media benchmark harness
//! execute identical rate-control and quality-tier logic.

use anyremote_windows_video::VideoCodec;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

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
        .max(u64::from(floor_mean).saturating_mul(codec_pct).div_ceil(100)) as u32;
    let peak = base_peak
        .saturating_mul(codec_pct)
        .div_ceil(100)
        .saturating_mul(scale)
        .div_ceil(100)
        .max(u64::from(floor_peak).saturating_mul(codec_pct).div_ceil(100))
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
    prev_sent: u64,
    prev_lost: u64,
    prev_cong: u64,
    initialized: bool,
}

impl AdaptiveRateController {
    /// Minimum sampling interval between QUIC path evaluations.
    pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
    const INCREASE_COOLDOWN: Duration = Duration::from_millis(1_000);
    const RECOVERY_HOLDOFF: Duration = Duration::from_secs(3);
    /// Deduplicate cascaded cancellations when a single persistent ARV2 stream
    /// reset drops all pipelined in-flight frames together.
    const FAILURE_BACKOFF_COOLDOWN: Duration = Duration::from_millis(400);
    const MIN_RTT_WINDOW: Duration = Duration::from_secs(60);
    const HIGH_RTT_MS: u64 = 200;
    const CLEAN_RTT_MS: u64 = 120;
    const DELAY_STREAK_LIMIT: u8 = 2;

    /// Create a fresh controller initialized at 100% scale.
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
            .max(6)
            .saturating_mul(2)
            .saturating_add(12)
            .clamp(24, 65)
    }

    fn clean_qdelay_ms(min_rtt_ms: u64) -> u64 {
        min_rtt_ms.max(6).saturating_add(6).clamp(14, 35)
    }

    fn cwnd_capacity_bps(cwnd_bytes: u64, rtt_ms: u64) -> u64 {
        if cwnd_bytes == 0 {
            return u64::from(ACTIVE_MAX_MEAN_BITRATE);
        }
        cwnd_bytes.saturating_mul(8_000) / rtt_ms.max(5)
    }

    /// True when the next telemetry sample should be fed.
    pub fn is_sample_due(&self, now: Instant) -> bool {
        !self.initialized || now.saturating_duration_since(self.last_sample) >= Self::SAMPLE_INTERVAL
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

    /// Record a video transmission deadline expiration or stream reset.
    /// Cascaded failures from the same stream reset within `400 ms` are
    /// deduplicated into a single `-25%` backoff step.
    pub fn on_delivery_failure(&mut self, now: Instant) -> Option<u8> {
        if self
            .last_failure_backoff
            .is_some_and(|prev| now.saturating_duration_since(prev) < Self::FAILURE_BACKOFF_COOLDOWN)
        {
            return None;
        }
        self.last_sample = now;
        self.high_rtt_streak = 0;
        self.high_delay_streak = 0;
        self.loss_or_cwnd_streak = 0;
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
        if now.saturating_duration_since(self.last_sample) < Self::SAMPLE_INTERVAL {
            return None;
        }
        let delta_sent = sent_packets.saturating_sub(self.prev_sent);
        let delta_lost = lost_packets.saturating_sub(self.prev_lost);
        let delta_cong = congestion_events.saturating_sub(self.prev_cong);
        self.last_sample = now;
        self.prev_sent = sent_packets;
        self.prev_lost = lost_packets;
        self.prev_cong = congestion_events;

        let clean_for_baseline =
            delta_lost == 0 && delta_cong == 0 && rtt_ms <= Self::CLEAN_RTT_MS;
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
        let active_target_bps = u64::from(ACTIVE_MAX_MEAN_BITRATE)
            .saturating_mul(u64::from(self.scale_pct))
            / 100;

        if rtt_ms >= Self::HIGH_RTT_MS {
            self.high_rtt_streak = self.high_rtt_streak.saturating_add(1);
        } else {
            self.high_rtt_streak = 0;
        }
        if queue_delay_ms >= warn_qdelay {
            self.high_delay_streak = self.high_delay_streak.saturating_add(1);
        } else {
            self.high_delay_streak = 0;
        }

        // Require 2 consecutive impaired samples (500 ms) so isolated Wi-Fi
        // scan spikes never trigger spurious bitrate cliff-drops, while
        // throughput-aware checks prevent healthy low-RTT cwnds (e.g. 64-138
        // KiB @ 6-13 ms = 80+ Mbps) from falsely tripping loss backoff or
        // deadlocking scale recovery.
        let high_loss = delta_sent >= 30 && delta_lost.saturating_mul(100) >= delta_sent * 4;
        let low_cwnd_loss = delta_cong >= 1
            && queue_delay_ms >= clean_qdelay
            && cwnd_bps < u64::from(ACTIVE_MAX_MEAN_BITRATE);
        if high_loss || low_cwnd_loss {
            self.loss_or_cwnd_streak = self.loss_or_cwnd_streak.saturating_add(1);
        } else {
            self.loss_or_cwnd_streak = 0;
        }
        let congested = self.loss_or_cwnd_streak >= 2
            || self.high_rtt_streak >= 2
            || self.high_delay_streak >= Self::DELAY_STREAK_LIMIT;
        let holdoff_elapsed = self.recovery_holdoff_until.is_none_or(|until| now >= until);
        let can_recover_bandwidth = delta_sent < 10 || cwnd_bps >= active_target_bps;
        let next = if congested {
            self.high_rtt_streak = 0;
            self.high_delay_streak = 0;
            self.loss_or_cwnd_streak = 0;
            let stepped =
                ((u32::from(self.scale_pct) * 3) / 4).max(u32::from(MIN_RATE_SCALE_PCT)) as u8;
            // Never let a transient cwnd sample cliff-drop scale from
            // 100% -> 15% in one step; bound cwnd cap to at most a 50% step.
            let floor_step = (u32::from(self.scale_pct) / 2).max(u32::from(MIN_RATE_SCALE_PCT)) as u8;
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
