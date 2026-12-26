//! Real-time media QUIC congestion controller (`RealtimeMediaController`).
//!
//! Replaces `quinn-proto 0.11`'s experimental `Bbr` for interactive low-latency
//! desktop/app streaming. Upstream `quinn-proto 0.11.19`'s `Bbr` has two severe
//! regressions on app-limited 60 FPS video over Wi-Fi / Tailscale:
//! 1. `Mode::Startup` never exits while app-limited and adds `bytes_acked`
//!    unboundedly (`cwnd` grew to 56.9 MB in live Surface sessions), defeating
//!    Quinn's `cwnd`-derived pacer and causing 315 KiB multi-Gbps line-rate dumps.
//! 2. `BandwidthEstimation` divides single-packet sizes by microsecond ACK
//!    inter-arrival deltas, hallucinating multi-Gbps bandwidth on Wi-Fi/TUN clumps.
//!
//! `RealtimeMediaController` uses:
//! - RTT-windowed (`>= max(min_rtt, 12 ms)`) delivery-rate sampling immune to
//!   micro-burst ACK clumping,
//! - Delay-gradient standing-queue control (`qd = conservative_rtt - min_rtt`)
//!   that keeps Quinn's pacer active with tight `<= 512 KiB` windows on LAN/Wi-Fi,
//! - Wireless-aware loss response: ignores isolated non-congestive loss when
//!   `qd <= 12 ms`, while draining router queues firmly when `qd > 12 ms`.

use quinn_proto::{
    RttEstimator,
    congestion::{Controller, ControllerFactory, ControllerMetrics},
};
use std::{
    any::Any,
    sync::Arc,
    time::{Duration, Instant},
};

const INITIAL_WINDOW_BYTES: u64 = 256 * 1024;
const HEALTHY_FLOOR_BYTES: u64 = 224 * 1024;
const WIRELESS_LOSS_FLOOR_BYTES: u64 = 160 * 1024;
const DRAIN_FLOOR_BYTES: u64 = 128 * 1024;
const MIN_WINDOW_BYTES: u64 = 64 * 1024;
const MAX_WINDOW_LOW_RTT_BYTES: u64 = 512 * 1024;
const MAX_WINDOW_WAN_BYTES: u64 = 768 * 1024;
const WAN_MIN_RTT_THRESHOLD: Duration = Duration::from_millis(30);
const MIN_BW_SAMPLE_SPAN: Duration = Duration::from_millis(12);
const MIN_RTT_EXPIRY: Duration = Duration::from_secs(20);
const MAX_PLAUSIBLE_BW_BYTES_PER_SEC: u64 = 250_000_000; // 2 Gbps ceiling
const BW_HISTORY_LEN: usize = 8;

/// Factory creating [`RealtimeMediaController`] instances for QUIC connections.
#[derive(Clone, Debug, Default)]
pub struct RealtimeMediaControllerConfig {
    initial_window: Option<u64>,
}

impl RealtimeMediaControllerConfig {
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = Some(value);
        self
    }
}

impl ControllerFactory for RealtimeMediaControllerConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let initial = self
            .initial_window
            .unwrap_or(INITIAL_WINDOW_BYTES)
            .clamp(MIN_WINDOW_BYTES, MAX_WINDOW_LOW_RTT_BYTES);
        Box::new(RealtimeMediaController::new(now, current_mtu, initial))
    }
}

#[derive(Clone, Debug)]
struct RealtimeMediaController {
    mtu: u64,
    initial_window: u64,
    cwnd: u64,
    /// Current RTT-windowed delivery rate accumulator.
    sample_start: Instant,
    sample_bytes: u64,
    sample_all_app_limited: bool,
    /// Circular buffer of recent RTT-windowed delivery rates (bytes/sec).
    bw_history: [u64; BW_HISTORY_LEN],
    bw_cursor: usize,
    /// Drift-protected min_rtt estimate.
    min_rtt: Option<Duration>,
    min_rtt_at: Instant,
    /// Most recent smoothed & queuing delay observations.
    last_srtt: Duration,
    last_qd_ms: u64,
    elevated_qd_streak: u8,
    /// Bytes ACKed during the current `on_ack`..`on_end_acks` batch.
    batch_acked: u64,
    /// Rate-limiting timestamps for delay drain & loss backoff (at most once/RTT).
    last_drain_at: Option<Instant>,
    last_loss_at: Option<Instant>,
}

impl RealtimeMediaController {
    fn new(now: Instant, current_mtu: u16, initial_window: u64) -> Self {
        Self {
            mtu: u64::from(current_mtu).max(1200),
            initial_window,
            cwnd: initial_window,
            sample_start: now,
            sample_bytes: 0,
            sample_all_app_limited: true,
            bw_history: [0; BW_HISTORY_LEN],
            bw_cursor: 0,
            min_rtt: None,
            min_rtt_at: now,
            last_srtt: Duration::from_millis(20),
            last_qd_ms: 0,
            elevated_qd_streak: 0,
            batch_acked: 0,
            last_drain_at: None,
            last_loss_at: None,
        }
    }

    fn min_cwnd(&self) -> u64 {
        (self.mtu * 16).max(MIN_WINDOW_BYTES)
    }

    fn max_cwnd(&self) -> u64 {
        if self
            .min_rtt
            .is_some_and(|r| r >= WAN_MIN_RTT_THRESHOLD)
        {
            MAX_WINDOW_WAN_BYTES
        } else {
            MAX_WINDOW_LOW_RTT_BYTES
        }
    }

    fn max_bw(&self) -> u64 {
        self.bw_history.iter().copied().max().unwrap_or(0)
    }

    fn record_bw(&mut self, bw: u64, app_limited: bool) {
        let clamped = bw.min(MAX_PLAUSIBLE_BW_BYTES_PER_SEC);
        if clamped == 0 {
            return;
        }
        let current_max = self.max_bw();
        if !app_limited || clamped > current_max {
            self.bw_history[self.bw_cursor] = clamped;
            self.bw_cursor = (self.bw_cursor + 1) % BW_HISTORY_LEN;
        }
    }

    fn estimated_bdp(&self) -> u64 {
        let bw = self.max_bw();
        let min_rtt = self.min_rtt.unwrap_or(self.last_srtt);
        if bw == 0 {
            return 0;
        }
        ((u128::from(bw) * min_rtt.as_micros()) / 1_000_000) as u64
    }

    fn pacing_rate_bps(&self) -> u64 {
        let srtt_us = self.last_srtt.as_micros().max(1_000);
        // Matches Quinn's internal pacer rate (`1.25 * cwnd / srtt`) in bits/sec.
        ((u128::from(self.cwnd) * 10_000_000) / srtt_us) as u64
    }

    fn on_ack_sample(
        &mut self,
        now: Instant,
        bytes: u64,
        app_limited: bool,
        srtt: Duration,
        conservative: Duration,
        path_min: Duration,
    ) {
        self.batch_acked = self.batch_acked.saturating_add(bytes);
        self.sample_bytes = self.sample_bytes.saturating_add(bytes);
        self.sample_all_app_limited &= app_limited;
        self.last_srtt = srtt;

        let min_rtt = match self.min_rtt {
            Some(prev) if path_min < prev => {
                self.min_rtt = Some(path_min);
                self.min_rtt_at = now;
                path_min
            }
            Some(_) if now.saturating_duration_since(self.min_rtt_at) >= MIN_RTT_EXPIRY => {
                let refreshed = srtt.min(conservative);
                self.min_rtt = Some(refreshed);
                self.min_rtt_at = now;
                refreshed
            }
            Some(prev) => prev,
            None => {
                let init = path_min.min(srtt);
                self.min_rtt = Some(init);
                self.min_rtt_at = now;
                init
            }
        };
        // Use smoothed RTT (not noisy single-packet conservative RTT) so
        // isolated Wi-Fi contention/scan spikes never trigger false queue drains.
        self.last_qd_ms = srtt.saturating_sub(min_rtt).as_millis() as u64;

        let min_span = min_rtt.max(MIN_BW_SAMPLE_SPAN);
        let span = now.saturating_duration_since(self.sample_start);
        if span >= min_span {
            let bw = ((u128::from(self.sample_bytes) * 1_000_000) / span.as_micros().max(1)) as u64;
            self.record_bw(bw, self.sample_all_app_limited);
            self.sample_start = now;
            self.sample_bytes = 0;
            self.sample_all_app_limited = true;
        }
    }
}

impl Controller for RealtimeMediaController {
    fn on_ack(
        &mut self,
        now: Instant,
        _sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.on_ack_sample(
            now,
            bytes,
            app_limited,
            rtt.get(),
            rtt.conservative(),
            rtt.min(),
        );
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        _in_flight: u64,
        app_limited: bool,
        _largest_packet_num_acked: Option<u64>,
    ) {
        let acked = std::mem::take(&mut self.batch_acked);
        if acked == 0 {
            return;
        }
        let min_cwnd = self.min_cwnd();
        let max_cwnd = self.max_cwnd();
        let bdp = self.estimated_bdp();
        let drain_cooldown = self.last_srtt.max(Duration::from_millis(20));
        let can_drain = self
            .last_drain_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= drain_cooldown);

        if self.last_qd_ms <= 14 {
            self.elevated_qd_streak = 0;
            // Healthy low-queue link: keep a responsive window (224..512 KiB)
            // so IDRs and dense photo-scroll frames pace smoothly without
            // multi-megabyte bufferbloat.
            let bdp_target = if bdp > 0 {
                bdp.saturating_mul(18) / 10 + self.mtu * 24
            } else {
                self.initial_window
            };
            let target = bdp_target.max(HEALTHY_FLOOR_BYTES).min(max_cwnd);
            if self.cwnd < target {
                let step = if app_limited {
                    (acked / 2).max(self.mtu)
                } else {
                    acked
                };
                self.cwnd = self.cwnd.saturating_add(step).min(target);
            } else if self.cwnd > max_cwnd {
                self.cwnd = max_cwnd;
            }
        } else if self.last_qd_ms <= 26 {
            self.elevated_qd_streak = 0;
            // Mild queue forming: hold/trim gently toward 1.35x BDP.
            let target = if bdp > 0 {
                (bdp.saturating_mul(135) / 100 + self.mtu * 20)
                    .max(DRAIN_FLOOR_BYTES)
                    .min(max_cwnd)
            } else {
                HEALTHY_FLOOR_BYTES.min(max_cwnd)
            };
            if self.cwnd > target && can_drain {
                self.cwnd = (self.cwnd.saturating_mul(95) / 100).max(target);
                self.last_drain_at = Some(now);
            }
        } else if can_drain {
            // Require 2 consecutive elevated-queue RTTs before draining so a
            // single 90-110 ms Wi-Fi scan pause never starves a congested link.
            self.elevated_qd_streak = self.elevated_qd_streak.saturating_add(1);
            self.last_drain_at = Some(now);
            if self.elevated_qd_streak >= 2 {
                let target = if bdp > 0 {
                    (bdp.saturating_mul(115) / 100 + self.mtu * 24)
                        .max(DRAIN_FLOOR_BYTES)
                        .min(max_cwnd)
                } else {
                    DRAIN_FLOOR_BYTES.min(max_cwnd)
                };
                if self.cwnd > target {
                    self.cwnd = (self.cwnd.saturating_mul(88) / 100)
                        .max(target)
                        .clamp(min_cwnd, max_cwnd);
                }
            }
        }
        self.cwnd = self.cwnd.clamp(min_cwnd, max_cwnd);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        if is_persistent_congestion {
            self.cwnd = (self.mtu * 4).max(4_800);
            self.last_loss_at = Some(now);
            return;
        }
        let cooldown = self.last_srtt.max(Duration::from_millis(20));
        if self
            .last_loss_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < cooldown)
        {
            return;
        }
        self.last_loss_at = Some(now);
        let min_cwnd = self.min_cwnd();
        let max_cwnd = self.max_cwnd();
        if self.last_qd_ms <= 25 {
            // Non-congestive wireless/Tailscale burst loss: avoid CUBIC
            // collapse while giving a gentle pacing breather.
            self.cwnd = (self.cwnd.saturating_mul(95) / 100)
                .max(WIRELESS_LOSS_FLOOR_BYTES)
                .min(max_cwnd);
        } else {
            // Queue-induced congestion loss: drain smoothly toward true BDP
            // without wiping the sliding bandwidth filter.
            let bdp_floor = self
                .estimated_bdp()
                .saturating_mul(110)
                .div_ceil(100)
                .max(DRAIN_FLOOR_BYTES);
            self.cwnd = (self.cwnd.saturating_mul(85) / 100)
                .max(bdp_floor)
                .clamp(min_cwnd, max_cwnd);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu).max(1200);
        self.cwnd = self.cwnd.clamp(self.min_cwnd(), self.max_cwnd());
    }

    fn window(&self) -> u64 {
        self.cwnd
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = ControllerMetrics::default();
        m.congestion_window = self.cwnd;
        m.pacing_rate = Some(self.pacing_rate_bps());
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.initial_window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_limited_video_never_inflates_cwnd_beyond_cap() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // Simulate 100,000 ACKed packets (~123 MB) of app-limited 60 FPS video.
        for i in 0..100_000u64 {
            let now = t0 + Duration::from_micros(i * 300);
            cc.on_ack_sample(
                now,
                1230,
                true,
                Duration::from_millis(8),
                Duration::from_millis(8),
                Duration::from_millis(7),
            );
            if i % 4 == 3 {
                cc.on_end_acks(now, 36_000, true, Some(i));
            }
        }
        assert!(
            cc.window() <= MAX_WINDOW_LOW_RTT_BYTES,
            "app-limited video must never inflate cwnd past {} (got {})",
            MAX_WINDOW_LOW_RTT_BYTES,
            cc.window()
        );
    }

    #[test]
    fn non_congestive_wireless_loss_preserves_window_while_queue_delay_drains() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);

        // Isolated Wi-Fi burst loss at qd=2 ms must NOT collapse cwnd like CUBIC.
        cc.on_ack_sample(
            t0 + Duration::from_millis(20),
            12_000,
            false,
            Duration::from_millis(9),
            Duration::from_millis(10),
            Duration::from_millis(8),
        );
        cc.on_end_acks(t0 + Duration::from_millis(20), 24_000, false, Some(10));
        for k in 1..=6u64 {
            let now = t0 + Duration::from_millis(20 + k * 25);
            cc.on_congestion_event(now, now, false, 2460);
        }
        assert!(
            cc.window() >= WIRELESS_LOSS_FLOOR_BYTES,
            "empty-queue wireless loss collapsed cwnd to {}",
            cc.window()
        );

        // Standing queue delay (qd=40 ms) on a 30 Mbps pipe must drain cwnd below 200 KiB.
        let mut now = t0 + Duration::from_millis(250);
        for _ in 0..15 {
            now += Duration::from_millis(20);
            // 30 Mbps * 20 ms = 75 KB delivered per 20 ms.
            cc.on_ack_sample(
                now,
                75_000,
                false,
                Duration::from_millis(45),
                Duration::from_millis(58),
                Duration::from_millis(18),
            );
            cc.on_end_acks(now, 150_000, false, None);
        }
        assert!(
            cc.window() < 200 * 1024,
            "standing queue delay must drain cwnd toward true BDP (got {} KiB)",
            cc.window() / 1024
        );
    }
}
