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
//! - Load-gated delay-gradient standing-queue control (`qd = srtt - min_rtt`)
//!   that ignores idle/app-limited Wi-Fi power-save RTT inflation and decaying
//!   jitter spikes while draining genuine bottleneck queues firmly and keeping
//!   Quinn's pacer active with tight `<= 384 KiB` windows on LAN/Wi-Fi,
//! - Wireless-aware loss response: ignores isolated non-congestive loss when
//!   `qd <= 36 ms` (or when flight is too small to overflow router queues),
//!   while draining router queues firmly on congestive loss.

use quinn_proto::{
    RttEstimator,
    congestion::{Controller, ControllerFactory, ControllerMetrics},
};
use std::{
    any::Any,
    sync::Arc,
    time::{Duration, Instant},
};

const INITIAL_WINDOW_BYTES: u64 = 192 * 1024;
const HEALTHY_FLOOR_BYTES: u64 = 192 * 1024;
const WIRELESS_LOSS_FLOOR_BYTES: u64 = 112 * 1024;
const DRAIN_FLOOR_BYTES: u64 = 44 * 1024;
const MIN_WINDOW_BYTES: u64 = 2_400;
const MAX_WINDOW_LOW_RTT_BYTES: u64 = 384 * 1024;
const MAX_WINDOW_WAN_BYTES: u64 = 768 * 1024;
const WAN_MIN_RTT_THRESHOLD: Duration = Duration::from_millis(30);
const IDLE_CWND_VALIDATION_GAP: Duration = Duration::from_millis(200);
const MIN_BW_SAMPLE_SPAN: Duration = Duration::from_millis(12);
const MIN_RTT_EXPIRY: Duration = Duration::from_secs(60);
const MIN_RTT_REFRESH_QUIET_AFTER_CONGESTION: Duration = Duration::from_secs(5);
const POST_DRAIN_CAUTIOUS_GROWTH_WINDOW: Duration = Duration::from_millis(800);
const POLICER_HOLD_WINDOW: Duration = Duration::from_secs(2);
const MAX_PLAUSIBLE_BW_BYTES_PER_SEC: u64 = 250_000_000; // 2 Gbps ceiling
const BW_HISTORY_LEN: usize = 8;

/// Queueing delay (`srtt - min_rtt`) thresholds in milliseconds.
///
/// Real Wi-Fi / Tailscale paths routinely show 5-18 ms of TXOP, beacon, and
/// WireGuard jitter even when uncongested, and periodic 25-55 ms contention
/// bursts briefly lift smoothed RTT to ~25-36 ms before decaying. Only queueing
/// delay sustained above `HEALTHY_QD_MS` while our sender actually has
/// meaningful bytes in flight (and `srtt` is not already falling) triggers a
/// congestion-window drain.
const HEALTHY_QD_MS: u64 = 18;
const ELEVATED_QD_MS: u64 = 38;
const MILD_DRAIN_STREAK: u8 = 3;
const ELEVATED_DRAIN_STREAK: u8 = 2;
const MILD_SRTT_FALL_MARGIN: Duration = Duration::from_millis(2);
const ELEVATED_SRTT_FALL_MARGIN: Duration = Duration::from_millis(8);
const NON_CONGESTIVE_LOSS_MAX_QD_MS: u64 = 36;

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
    /// Drift-protected min_rtt estimate and last observed Quinn lifetime path_min.
    min_rtt: Option<Duration>,
    min_rtt_at: Instant,
    last_path_min: Option<Duration>,
    /// Most recent smoothed & queuing delay observations.
    last_srtt: Duration,
    last_qd_ms: u64,
    queue_streak: u8,
    prev_eval_srtt: Option<Duration>,
    /// Per-RTT load telemetry distinguishing self-induced queues from idle
    /// Wi-Fi power-save RTT inflation.
    eval_peak_in_flight: u64,
    eval_saw_cwnd_limited: bool,
    last_load_active: bool,
    /// Bytes ACKed during the current `on_ack`..`on_end_acks` batch.
    batch_acked: u64,
    /// Rate-limiting timestamps for idle validation, queue evaluation, drain & loss.
    last_ack_at: Option<Instant>,
    last_qd_eval_at: Option<Instant>,
    last_drain_at: Option<Instant>,
    last_loss_at: Option<Instant>,
    /// Two-bucket sliding ACK/loss window detecting shallow-buffer/policer
    /// capacity loss (high loss rate at low queueing delay, e.g. 5G cellular /
    /// ISP UDP policers) without misclassifying isolated Wi-Fi micro-drops.
    loss_win_start: Instant,
    prev_win_acked: u64,
    prev_win_lost: u64,
    curr_win_acked: u64,
    curr_win_lost: u64,
    loss_epoch_streak: u8,
    last_policer_loss_at: Option<Instant>,
    /// Enforced shallow-buffer policer ceiling latched on policer loss.
    /// During `POLICER_HOLD_WINDOW`, `cwnd` holds at `<= policer_ssthresh`
    /// (zero overshoot / zero drops); afterwards it probes gently (`+1 MTU /
    /// 4 RTTs`) until headroom above the policer is proven, and any near-ceiling
    /// probe drop re-arms the quiet hold window instead of oscillating.
    policer_ssthresh: Option<u64>,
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
            last_path_min: None,
            last_srtt: Duration::from_millis(20),
            last_qd_ms: 0,
            queue_streak: 0,
            prev_eval_srtt: None,
            eval_peak_in_flight: 0,
            eval_saw_cwnd_limited: false,
            last_load_active: false,
            batch_acked: 0,
            last_ack_at: None,
            last_qd_eval_at: None,
            last_drain_at: None,
            last_loss_at: None,
            loss_win_start: now,
            prev_win_acked: 0,
            prev_win_lost: 0,
            curr_win_acked: 0,
            curr_win_lost: 0,
            loss_epoch_streak: 0,
            last_policer_loss_at: None,
            policer_ssthresh: None,
        }
    }

    fn min_cwnd(&self) -> u64 {
        // RFC 9002 §7.6.2 minimum congestion window (`2 * mtu`): allows
        // low-RTT policed WAN links (e.g. 2.8 Mbps @ 13 ms, BDP ~ 4.5 KB) to
        // settle cleanly at true BDP without chronic >50% excess-rate drops.
        (self.mtu * 2).max(MIN_WINDOW_BYTES)
    }

    fn maybe_roll_loss_window(&mut self, now: Instant) {
        let span = self.last_srtt.max(Duration::from_millis(50));
        let elapsed = now.saturating_duration_since(self.loss_win_start);
        if elapsed < span {
            return;
        }
        if self.curr_win_lost == 0 {
            self.loss_epoch_streak = 0;
        }
        if elapsed >= span.saturating_mul(2) {
            self.prev_win_acked = 0;
            self.prev_win_lost = 0;
        } else {
            self.prev_win_acked = self.curr_win_acked;
            self.prev_win_lost = self.curr_win_lost;
        }
        self.curr_win_acked = 0;
        self.curr_win_lost = 0;
        self.loss_win_start = now;
    }

    fn clear_stale_bw_history(&mut self) {
        self.bw_history = [0; BW_HISTORY_LEN];
        self.bw_cursor = 0;
    }

    fn clamp_bw_history_to_cwnd(&mut self, cwnd_bytes: u64) {
        let min_rtt_us = self
            .min_rtt
            .unwrap_or(self.last_srtt)
            .as_micros()
            .max(1_000);
        let max_bw = ((u128::from(cwnd_bytes) * 1_000_000) / min_rtt_us)
            .min(u128::from(MAX_PLAUSIBLE_BW_BYTES_PER_SEC)) as u64;
        for slot in &mut self.bw_history {
            if *slot > max_bw {
                *slot = max_bw;
            }
        }
    }

    /// RTT-proportional drain floor: 44 KiB on <=15 ms LAN/Wi-Fi (bounding
    /// 15 Mbps standing queues to ~17 ms while preserving burst survival across
    /// routine Wi-Fi jitter), scaling smoothly at ~2.8 KB/ms (~22 Mbps BDP)
    /// up to 128 KiB on 45+ ms WAN so long-RTT links never starve under loss.
    fn drain_floor(&self) -> u64 {
        let min_rtt_ms = self.min_rtt.unwrap_or(self.last_srtt).as_millis() as u64;
        min_rtt_ms
            .saturating_mul(2_800)
            .clamp(DRAIN_FLOOR_BYTES, 128 * 1024)
    }

    fn wireless_loss_floor(&self) -> u64 {
        let min_rtt_ms = self.min_rtt.unwrap_or(self.last_srtt).as_millis() as u64;
        min_rtt_ms
            .saturating_mul(3_600)
            .clamp(WIRELESS_LOSS_FLOOR_BYTES, 160 * 1024)
    }

    fn active_flight_threshold(&self) -> u64 {
        self.drain_floor().max(self.mtu * 24).max(self.cwnd / 3)
    }

    fn max_cwnd(&self) -> u64 {
        if self.min_rtt.is_some_and(|r| r >= WAN_MIN_RTT_THRESHOLD) {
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
        self.maybe_roll_loss_window(now);
        self.curr_win_acked = self.curr_win_acked.saturating_add(bytes);

        // Quinn's `RttEstimator::min()` starts at the synthetic `initial_rtt`
        // (e.g. 30 ms) until the first real RTT sample replaces it (`min` jumps
        // upward once if true path RTT > initial_rtt, then only decreases).
        // Adopt that one-time replacement immediately so WAN links (>30 ms RTT)
        // never suffer a permanent fake queueing-delay offset, while ignoring
        // stale lifetime `path_min` values after a clean route-shift refresh.
        let path_min_replaced_initial = self.last_path_min.is_some_and(|prev| path_min > prev);
        let path_min_improved = self.last_path_min.is_none_or(|prev| path_min < prev);
        if path_min_replaced_initial || path_min_improved {
            self.last_path_min = Some(path_min);
        }

        let quiet_for_refresh = app_limited
            && self.queue_streak == 0
            && srtt <= Duration::from_millis(120)
            && self.last_drain_at.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= MIN_RTT_REFRESH_QUIET_AFTER_CONGESTION
            })
            && self.last_loss_at.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= MIN_RTT_REFRESH_QUIET_AFTER_CONGESTION
            });

        let min_rtt = match self.min_rtt {
            Some(_) if path_min_replaced_initial => {
                let real_init = path_min.min(srtt);
                self.min_rtt = Some(real_init);
                self.min_rtt_at = now;
                real_init
            }
            Some(prev) if path_min_improved && path_min < prev => {
                self.min_rtt = Some(path_min);
                self.min_rtt_at = now;
                path_min
            }
            Some(prev) if srtt < prev => {
                self.min_rtt = Some(srtt);
                self.min_rtt_at = now;
                srtt
            }
            Some(_)
                if now.saturating_duration_since(self.min_rtt_at) >= MIN_RTT_EXPIRY
                    && quiet_for_refresh =>
            {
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
        in_flight: u64,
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

        let policer_holding = self
            .last_policer_loss_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < POLICER_HOLD_WINDOW);

        // RFC 7661 style idle validation: after a quiet gap (>200 ms), trim any
        // stale oversized window back toward BDP while preserving
        // HEALTHY_FLOOR_BYTES on clean links (never inflating a policed path).
        if self
            .last_ack_at
            .is_some_and(|prev| now.saturating_duration_since(prev) >= IDLE_CWND_VALIDATION_GAP)
        {
            let idle_cap = if let Some(ssthresh) = self.policer_ssthresh {
                if policer_holding {
                    ssthresh.clamp(min_cwnd, max_cwnd)
                } else {
                    self.cwnd.max(ssthresh).clamp(min_cwnd, max_cwnd)
                }
            } else if bdp > 0 {
                (bdp.saturating_mul(15) / 10 + self.mtu * 16)
                    .max(HEALTHY_FLOOR_BYTES)
                    .min(max_cwnd)
            } else {
                self.initial_window.min(max_cwnd)
            };
            self.cwnd = self.cwnd.min(idle_cap);
            self.queue_streak = 0;
            self.prev_eval_srtt = None;
            self.eval_peak_in_flight = 0;
            self.eval_saw_cwnd_limited = false;
        }
        self.last_ack_at = Some(now);

        let peak_in_flight = in_flight.saturating_add(acked);
        self.eval_peak_in_flight = self.eval_peak_in_flight.max(peak_in_flight);
        self.eval_saw_cwnd_limited |= !app_limited;

        let eval_interval = self.last_srtt.max(Duration::from_millis(25));
        let can_eval_queue = self
            .last_qd_eval_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= eval_interval);

        if self.last_qd_ms <= HEALTHY_QD_MS {
            self.queue_streak = 0;
            self.prev_eval_srtt = Some(self.last_srtt);
            if can_eval_queue {
                self.last_load_active = self.eval_saw_cwnd_limited
                    || self.eval_peak_in_flight >= self.active_flight_threshold();
                self.eval_peak_in_flight = 0;
                self.eval_saw_cwnd_limited = false;
                self.last_qd_eval_at = Some(now);
            }

            // Healthy low-queue link: keep at least HEALTHY_FLOOR_BYTES (192 KiB
            // for crisp 2880x1824 IDRs and 60 FPS scroll bursts, capped at 384 KiB
            // on LAN/Wi-Fi). After a shallow-buffer policer cut, hold quietly at
            // `policer_ssthresh` for `POLICER_HOLD_WINDOW` (matching Quinn's
            // hardcoded 1.25x pacer without overshooting the policer burst
            // bucket), then probe gently (`+1 MTU / 4 RTTs`) near the ceiling
            // and ramp linearly (`+2 MTU / RTT`) once headroom is proven.
            let target = if policer_holding {
                self.policer_ssthresh
                    .unwrap_or(self.cwnd)
                    .clamp(min_cwnd, max_cwnd)
            } else {
                let bdp_target = if bdp > 0 {
                    bdp.saturating_mul(18) / 10 + self.mtu * 16
                } else {
                    self.initial_window
                };
                bdp_target.max(HEALTHY_FLOOR_BYTES).min(max_cwnd)
            };

            if self.cwnd < target {
                let recently_drained = self.last_drain_at.is_some_and(|prev| {
                    now.saturating_duration_since(prev) < POST_DRAIN_CAUTIOUS_GROWTH_WINDOW
                });
                let step = if let Some(ssthresh) = self.policer_ssthresh {
                    let probe_headroom_threshold =
                        ssthresh.saturating_mul(3) / 2 + self.mtu.saturating_mul(4);
                    if self.cwnd < probe_headroom_threshold {
                        // Gentle probe above a previously observed policer ceiling:
                        // +1 MTU every 4 RTTs keeps probe drops rare (~0.4/s).
                        (acked.saturating_mul(self.mtu) / self.cwnd.max(self.mtu).saturating_mul(4))
                            .max(1)
                    } else {
                        // Headroom well above the old policer ceiling is proven;
                        // recover linearly (+2 MTU/RTT) back to HEALTHY_FLOOR_BYTES.
                        (acked.saturating_mul(self.mtu * 2) / self.cwnd.max(self.mtu)).max(1)
                    }
                } else if recently_drained {
                    (acked.saturating_mul(self.mtu) / self.cwnd.max(self.mtu)).max(1)
                } else if app_limited {
                    (acked / 2).max(self.mtu)
                } else {
                    acked
                };
                self.cwnd = self.cwnd.saturating_add(step).min(target);
            } else if self.cwnd > max_cwnd {
                self.cwnd = max_cwnd;
            }
            if !policer_holding && self.cwnd >= HEALTHY_FLOOR_BYTES {
                self.policer_ssthresh = None;
            }
        } else if can_eval_queue {
            let queue_driven_by_us = self.eval_saw_cwnd_limited
                || self.eval_peak_in_flight >= self.active_flight_threshold();
            self.last_load_active = queue_driven_by_us;
            self.eval_peak_in_flight = 0;
            self.eval_saw_cwnd_limited = false;
            self.last_qd_eval_at = Some(now);

            if !queue_driven_by_us {
                // Idle or light app-limited traffic (e.g. Wi-Fi 802.11 power-save):
                // our flight is too small to create a standing bottleneck queue,
                // so shrinking cwnd would only starve the next scroll burst or IDR.
                self.queue_streak = 0;
                self.prev_eval_srtt = Some(self.last_srtt);
            } else {
                let elevated = self.last_qd_ms > ELEVATED_QD_MS;
                let fall_margin = if elevated {
                    ELEVATED_SRTT_FALL_MARGIN
                } else {
                    MILD_SRTT_FALL_MARGIN
                };
                let srtt_falling = self
                    .prev_eval_srtt
                    .is_some_and(|prev| self.last_srtt.saturating_add(fall_margin) < prev);
                self.prev_eval_srtt = Some(self.last_srtt);

                if srtt_falling {
                    // Queue or Wi-Fi contention spike is already draining on its
                    // own; hold cwnd during the EWMA decay tail instead of
                    // over-draining below healthy burst capacity.
                    self.queue_streak = self.queue_streak.saturating_sub(1);
                } else {
                    self.queue_streak = self.queue_streak.saturating_add(1);
                    let required_streak = if elevated {
                        ELEVATED_DRAIN_STREAK
                    } else {
                        MILD_DRAIN_STREAK
                    };
                    if self.queue_streak >= required_streak {
                        let floor = self.drain_floor();
                        let (target, mul) = if elevated {
                            let t = if bdp > 0 {
                                (bdp.saturating_mul(115) / 100 + self.mtu * 10)
                                    .max(floor)
                                    .min(max_cwnd)
                            } else {
                                floor.min(max_cwnd)
                            };
                            (t, 85u64)
                        } else {
                            let t = if bdp > 0 {
                                (bdp.saturating_mul(135) / 100 + self.mtu * 12)
                                    .max(floor)
                                    .min(max_cwnd)
                            } else {
                                HEALTHY_FLOOR_BYTES.max(floor).min(max_cwnd)
                            };
                            (t, 94u64)
                        };
                        if self.cwnd > target {
                            self.cwnd = (self.cwnd.saturating_mul(mul) / 100)
                                .max(target)
                                .clamp(min_cwnd, max_cwnd);
                            self.last_drain_at = Some(now);
                        }
                    }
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
        lost_bytes: u64,
    ) {
        self.maybe_roll_loss_window(now);
        self.curr_win_lost = self.curr_win_lost.saturating_add(lost_bytes.max(self.mtu));

        if is_persistent_congestion {
            self.clear_stale_bw_history();
            self.cwnd = self.min_cwnd().min(self.cwnd);
            self.last_loss_at = Some(now);
            self.last_policer_loss_at = Some(now);
            self.policer_ssthresh = Some(self.cwnd);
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
        self.loss_epoch_streak = self.loss_epoch_streak.saturating_add(1);

        let already_policed = self
            .last_policer_loss_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < POLICER_HOLD_WINDOW);
        let policer_active = already_policed || self.policer_ssthresh.is_some();
        let recent_acked = self.prev_win_acked.saturating_add(self.curr_win_acked);
        let recent_lost = self.prev_win_lost.saturating_add(self.curr_win_lost);
        let recent_total = recent_acked.saturating_add(recent_lost);
        let heavy_policer_loss = (recent_acked >= self.mtu * 12
            && recent_lost >= self.mtu * 8
            && recent_lost.saturating_mul(100) >= recent_total.saturating_mul(10))
            || (policer_active
                && recent_total >= self.mtu * 4
                && recent_lost >= self.mtu * 2
                && recent_lost.saturating_mul(100) >= recent_total.saturating_mul(8));
        let sustained_loss = self.loss_epoch_streak >= 4 && recent_lost >= self.mtu * 16;
        // Re-confirm the policer ceiling even on a single-packet probe drop
        // near `policer_ssthresh` (or >= 4% low-qd loss while policed), so
        // bulk uploads re-enter the quiet hold window instead of oscillating
        // into the policer wall every 2 RTTs.
        let policer_probe_loss = self.policer_ssthresh.is_some_and(|ssthresh| {
            self.last_qd_ms <= ELEVATED_QD_MS
                && (self.cwnd <= ssthresh.saturating_add(self.mtu * 6)
                    || recent_lost.saturating_mul(100) >= recent_total.saturating_mul(4))
        });

        let min_cwnd = self.min_cwnd();
        let max_cwnd = self.max_cwnd();
        if heavy_policer_loss || sustained_loss || policer_probe_loss {
            // Shallow-buffer / ISP / 5G cellular policer loss (high sustained
            // packet drop or near-ceiling probe drop without building deep
            // standing queues). Cut `cwnd` to 78% (compensating for Quinn's
            // hardcoded 1.25x pacer so `0.78 * 1.25 = 0.975x` stays quietly
            // below the policer ceiling), clamp stale pre-cut bandwidth
            // history, and re-arm the quiet hold window.
            let reduced = (self.cwnd.saturating_mul(78) / 100).max(min_cwnd);
            self.cwnd = reduced.min(self.cwnd).clamp(min_cwnd, max_cwnd);
            if !already_policed && !policer_probe_loss {
                self.clear_stale_bw_history();
            } else {
                self.clamp_bw_history_to_cwnd(self.cwnd);
            }
            self.last_drain_at = Some(now);
            self.last_policer_loss_at = Some(now);
            self.policer_ssthresh = Some(self.cwnd);
        } else if !policer_active
            && (self.last_qd_ms <= NON_CONGESTIVE_LOSS_MAX_QD_MS || !self.last_load_active)
        {
            // Isolated non-congestive wireless/Tailscale micro-loss (empty
            // queue or idle power-save drop): avoid CUBIC collapse while
            // strictly preserving monotonicity (`min(self.cwnd)` so loss can
            // never inflate a previously drained window).
            let bdp = self.estimated_bdp();
            let floor = (bdp.saturating_mul(120) / 100 + self.mtu * 14)
                .max(self.wireless_loss_floor())
                .min(max_cwnd);
            let reduced = (self.cwnd.saturating_mul(95) / 100).max(floor);
            self.cwnd = reduced.min(self.cwnd).clamp(min_cwnd, max_cwnd);
        } else {
            // Queue-induced congestion loss under active load (or residual
            // non-burst loss while policer recovery has not yet proven clean
            // healthy capacity): drain monotonically without increasing cwnd.
            let bdp = self.estimated_bdp();
            let bdp_floor = if policer_active {
                min_cwnd
            } else {
                (bdp.saturating_mul(115) / 100 + self.mtu * 10)
                    .max(self.drain_floor())
                    .min(max_cwnd)
            };
            let reduced = (self.cwnd.saturating_mul(85) / 100).max(bdp_floor);
            self.cwnd = reduced.min(self.cwnd).clamp(min_cwnd, max_cwnd);
            self.last_drain_at = Some(now);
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

        // Standing queue delay (qd=27 ms) on a 30 Mbps pipe must drain cwnd below 200 KiB.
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

    #[test]
    fn low_rtt_airtime_capped_wifi_drains_below_old_128kib_floor() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // Simulate a 5 ms LAN Wi-Fi link airtime-capped at ~15 Mbps (1.875 MB/s)
        // with zero packet loss and a growing 60 ms standing queue.
        let mut now = t0;
        for _ in 0..30 {
            now += Duration::from_millis(25);
            // 15 Mbps * 25 ms = 46,875 bytes delivered per 25 ms.
            cc.on_ack_sample(
                now,
                46_875,
                false,
                Duration::from_millis(65),
                Duration::from_millis(70),
                Duration::from_millis(5),
            );
            cc.on_end_acks(now, 90_000, false, None);
        }
        assert!(
            cc.window() <= 48 * 1024,
            "5 ms / 15 Mbps airtime-capped Wi-Fi must drain cwnd <= 48 KiB to clear queue (got {} KiB)",
            cc.window() / 1024
        );
    }

    #[test]
    fn idle_wifi_power_save_rtt_never_drains_cwnd() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // Establish 5 ms active Wi-Fi min_rtt baseline.
        cc.on_ack_sample(
            t0 + Duration::from_millis(15),
            24_600,
            true,
            Duration::from_millis(6),
            Duration::from_millis(6),
            Duration::from_millis(5),
        );
        cc.on_end_acks(t0 + Duration::from_millis(15), 12_300, true, Some(20));

        // Simulate 5 seconds of 0.04 Mbps idle traffic (1 packet every 100 ms)
        // while Surface ARM64 Wi-Fi power-save inflates srtt to 25-35 ms (qd = 20-30 ms).
        let mut now = t0 + Duration::from_millis(100);
        for i in 0..50u64 {
            now += Duration::from_millis(100);
            let srtt = Duration::from_millis(if i % 4 == 0 { 35 } else { 26 });
            cc.on_ack_sample(now, 500, true, srtt, srtt, Duration::from_millis(5));
            cc.on_end_acks(now, 0, true, Some(21 + i));
        }
        assert!(
            cc.window() >= HEALTHY_FLOOR_BYTES,
            "idle Wi-Fi power-save must never collapse cwnd below {} KiB (got {} KiB)",
            HEALTHY_FLOOR_BYTES / 1024,
            cc.window() / 1024
        );
    }

    #[test]
    fn routine_wifi_jitter_bursts_preserve_healthy_cwnd() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // Establish 5 ms clean baseline during active 60 FPS video.
        let mut now = t0;
        for _ in 0..10 {
            now += Duration::from_millis(16);
            cc.on_ack_sample(
                now,
                40_000,
                true,
                Duration::from_millis(9),
                Duration::from_millis(10),
                Duration::from_millis(5),
            );
            cc.on_end_acks(now, 40_000, true, None);
        }

        // Inject 5 periodic 25-50 ms Wi-Fi contention bursts whose srtt rises
        // briefly and then decays back down as the burst clears.
        for _ in 0..5 {
            let spike_srtts = [18u64, 30, 42, 34, 26, 20, 14, 10, 9, 9, 9, 9];
            for srtt_ms in spike_srtts {
                now += Duration::from_millis(25);
                cc.on_ack_sample(
                    now,
                    48_000,
                    true,
                    Duration::from_millis(srtt_ms),
                    Duration::from_millis(srtt_ms + 4),
                    Duration::from_millis(5),
                );
                cc.on_end_acks(now, 50_000, true, None);
            }
        }
        assert!(
            cc.window() >= HEALTHY_FLOOR_BYTES,
            "routine Wi-Fi jitter spikes must not collapse cwnd (got {} KiB)",
            cc.window() / 1024
        );
    }

    #[test]
    fn sustained_60fps_burst_maintains_high_pacing_capacity() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // Active 60 FPS 2880x1824 scroll (~25 Mbps = 52 KB per 16.7 ms) across
        // an idle pause (>200 ms) followed by sustained scrolling at 5-12 ms RTT.
        let mut now = t0 + Duration::from_millis(500);
        for _ in 0..120 {
            now += Duration::from_millis(17);
            cc.on_ack_sample(
                now,
                52_000,
                true,
                Duration::from_millis(11),
                Duration::from_millis(13),
                Duration::from_millis(5),
            );
            cc.on_end_acks(now, 60_000, true, None);
        }
        assert!(
            cc.window() >= 192 * 1024,
            "healthy 60 FPS scroll must stay >= 192 KiB (not pinned at 96 KiB; got {} KiB)",
            cc.window() / 1024
        );
        assert!(cc.window() <= MAX_WINDOW_LOW_RTT_BYTES);
    }

    #[test]
    fn min_rtt_does_not_drift_upward_during_drain_and_adopts_clean_route_shift() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        cc.on_ack_sample(
            t0 + Duration::from_millis(20),
            40_000,
            false,
            Duration::from_millis(6),
            Duration::from_millis(6),
            Duration::from_millis(5),
        );
        cc.on_end_acks(t0 + Duration::from_millis(20), 80_000, false, None);

        // Sustained congestion past MIN_RTT_EXPIRY must NOT drift min_rtt upward.
        let mut now = t0 + Duration::from_secs(65);
        for _ in 0..6 {
            now += Duration::from_millis(50);
            cc.on_ack_sample(
                now,
                40_000,
                false,
                Duration::from_millis(65),
                Duration::from_millis(70),
                Duration::from_millis(5),
            );
            cc.on_end_acks(now, 80_000, false, None);
        }
        assert_eq!(cc.min_rtt, Some(Duration::from_millis(5)));

        // After congestion clears and stays quiet past MIN_RTT_REFRESH_QUIET_AFTER_CONGESTION,
        // a permanent route shift (e.g. direct -> DERP at 42 ms) is adopted cleanly
        // even though Quinn's lifetime path_min remains 5 ms.
        let clean = now + Duration::from_secs(10);
        cc.queue_streak = 0;
        cc.on_ack_sample(
            clean,
            10_000,
            true,
            Duration::from_millis(42),
            Duration::from_millis(42),
            Duration::from_millis(5),
        );
        assert_eq!(cc.min_rtt, Some(Duration::from_millis(42)));
    }

    #[test]
    fn wan_replaces_synthetic_initial_rtt_on_first_real_sample() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1230, INITIAL_WINDOW_BYTES);
        // First ACK in quinn-proto fires on_ack BEFORE rtt.update(), so
        // rtt.min() still holds synthetic initial_rtt (30 ms).
        cc.on_ack_sample(
            t0 + Duration::from_millis(44),
            1230,
            true,
            Duration::from_millis(30),
            Duration::from_millis(30),
            Duration::from_millis(30),
        );
        assert_eq!(cc.min_rtt, Some(Duration::from_millis(30)));

        // Next ACK reflects Quinn's first real 44 ms WAN RTT measurement.
        cc.on_ack_sample(
            t0 + Duration::from_millis(88),
            12_300,
            false,
            Duration::from_millis(44),
            Duration::from_millis(44),
            Duration::from_millis(44),
        );
        assert_eq!(cc.min_rtt, Some(Duration::from_millis(44)));
        assert_eq!(cc.last_qd_ms, 0);
        assert!(
            cc.drain_floor() >= 120 * 1024,
            "44 ms WAN drain floor must scale to ~120 KiB, not 30 ms initial_rtt (got {} KiB)",
            cc.drain_floor() / 1024
        );
    }

    #[test]
    fn shallow_buffer_5g_policer_loss_drains_cwnd_and_avoids_192kib_bounce() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1200, INITIAL_WINDOW_BYTES);

        // Start on a fast 5 ms LAN Wi-Fi link (~100 Mbps) to seed high bw_history.
        let mut now = t0;
        for _ in 0..8 {
            now += Duration::from_millis(16);
            cc.on_ack_sample(
                now,
                200_000,
                false,
                Duration::from_millis(7),
                Duration::from_millis(8),
                Duration::from_millis(5),
            );
            cc.on_end_acks(now, 150_000, false, None);
        }
        assert!(cc.window() >= 192 * 1024);

        // Hand over to a 5G cellular / Tailscale path policed at ~3 Mbps
        // (375 KB/s -> ~11 KB delivered per 30 ms RTT) with shallow tail-drop
        // (qd stays 4-8 ms, well below NON_CONGESTIVE_LOSS_MAX_QD_MS=36 ms)
        // dropping ~40% of excess packets.
        for _ in 0..16 {
            now += Duration::from_millis(30);
            cc.on_ack_sample(
                now,
                11_250,
                false,
                Duration::from_millis(29),
                Duration::from_millis(32),
                Duration::from_millis(23),
            );
            cc.on_end_acks(now, 40_000, false, None);
            cc.on_congestion_event(now, now, false, 7_200);
        }
        assert!(
            cc.window() <= 32 * 1024,
            "5G shallow-buffer policer must drain cwnd <= 32 KiB instead of holding 192 KiB (got {} KiB)",
            cc.window() / 1024
        );

        // Subsequent clean ACKs within the 5 s policer recovery window must
        // probe linearly instead of snapping straight back to 192 KiB.
        for _ in 0..5 {
            now += Duration::from_millis(30);
            cc.on_ack_sample(
                now,
                11_250,
                true,
                Duration::from_millis(25),
                Duration::from_millis(26),
                Duration::from_millis(23),
            );
            cc.on_end_acks(now, 12_000, true, None);
        }
        assert!(
            cc.window() <= 40 * 1024,
            "policer recovery must ramp smoothly rather than snapping to 192 KiB (got {} KiB)",
            cc.window() / 1024
        );
    }

    #[test]
    fn low_rtt_policer_drains_to_bdp_never_inflates_on_loss_and_probes_linearly_after_window() {
        let t0 = Instant::now();
        let mut cc = RealtimeMediaController::new(t0, 1232, INITIAL_WINDOW_BYTES);
        let mut now = t0;

        // Reproduces live 13-14 ms WAN path policed at ~2.8 Mbps (~350 KB/s,
        // BDP ~ 4.55 KB) during bulk file copy: initial 192 KiB window dumps
        // packets into the policer, triggering sustained low-qd loss.
        for _ in 0..25 {
            now += Duration::from_millis(25);
            cc.on_ack_sample(
                now,
                8_750,
                false,
                Duration::from_millis(15),
                Duration::from_millis(17),
                Duration::from_millis(13),
            );
            cc.on_end_acks(now, cc.window(), false, None);
            let before = cc.window();
            cc.on_congestion_event(now, now, false, 4_928);
            assert!(
                cc.window() <= before,
                "congestion event must never inflate cwnd ({before} -> {})",
                cc.window()
            );
        }
        assert!(
            cc.window() < 8 * 1024,
            "13 ms / 2.8 Mbps policed link must drain cwnd below 8 KiB (got {} B)",
            cc.window()
        );

        // Even if the loss window rolls over with tiny acked volume (< 16*mtu)
        // and a single loss arrives, cwnd must NEVER teleport back to 112 KiB.
        now += Duration::from_millis(120);
        cc.on_ack_sample(
            now,
            2_464,
            false,
            Duration::from_millis(15),
            Duration::from_millis(16),
            Duration::from_millis(13),
        );
        cc.on_end_acks(now, cc.window(), false, None);
        let pre_rollover = cc.window();
        cc.on_congestion_event(now, now, false, 1_232);
        assert!(
            cc.window() <= pre_rollover,
            "post-rollover loss must never jump cwnd up ({pre_rollover} -> {})",
            cc.window()
        );

        // During `POLICER_HOLD_WINDOW` (2 s), cwnd holds quietly at
        // `policer_ssthresh` without overshooting the policer ceiling.
        let hold_steps = (POLICER_HOLD_WINDOW.as_millis() / 25).saturating_sub(4);
        for _ in 0..hold_steps {
            now += Duration::from_millis(25);
            cc.on_ack_sample(
                now,
                8_750,
                false,
                Duration::from_millis(14),
                Duration::from_millis(15),
                Duration::from_millis(13),
            );
            cc.on_end_acks(now, cc.window(), false, None);
        }
        let during_hold = cc.window();
        assert!(
            during_hold <= pre_rollover,
            "during policer hold window cwnd must stay <= ssthresh (got {} B vs {} B)",
            during_hold,
            pre_rollover
        );

        // Cross the hold boundary: cwnd probes gently (+1 MTU / 4 RTTs) rather
        // than exploding to 192 KiB.
        for _ in 0..16 {
            now += Duration::from_millis(25);
            cc.on_ack_sample(
                now,
                8_750,
                false,
                Duration::from_millis(14),
                Duration::from_millis(15),
                Duration::from_millis(13),
            );
            cc.on_end_acks(now, cc.window(), false, None);
        }
        let after_expiry_probe = cc.window();
        assert!(
            after_expiry_probe > during_hold && after_expiry_probe < 16 * 1024,
            "expiring policer hold window mid-copy must probe gently, not explode to 192 KiB (during={} B, after={} B)",
            during_hold,
            after_expiry_probe
        );

        // Even a single-packet probe overshoot after the hold window expires
        // must immediately cut cwnd and re-arm the quiet policer hold.
        cc.on_congestion_event(now, now, false, 1_232);
        assert!(
            cc.window() < after_expiry_probe,
            "post-hold 1-packet probe loss must reduce cwnd immediately (before={} B, after={} B)",
            after_expiry_probe,
            cc.window()
        );
        assert_eq!(cc.last_policer_loss_at, Some(now));

        // Advance past the newly re-armed hold window, then hand over to fast
        // Wi-Fi (~100 Mbps, 0 loss): cwnd recovers cleanly to
        // HEALTHY_FLOOR_BYTES within ~1.6 s and clears `policer_ssthresh`.
        now += POLICER_HOLD_WINDOW + Duration::from_millis(50);
        for _ in 0..120 {
            now += Duration::from_millis(15);
            cc.on_ack_sample(
                now,
                cc.window(),
                false,
                Duration::from_millis(14),
                Duration::from_millis(14),
                Duration::from_millis(13),
            );
            cc.on_end_acks(now, cc.window(), false, None);
        }
        assert!(
            cc.window() >= HEALTHY_FLOOR_BYTES,
            "fast clean link must recover to HEALTHY_FLOOR_BYTES (got {} KiB)",
            cc.window() / 1024
        );
        assert!(cc.policer_ssthresh.is_none());
    }

    #[test]
    fn sustained_shallow_policer_bulk_upload_stays_low_loss_and_recovers_on_handover() {
        let t0 = Instant::now();
        let mtu = 1232u64;
        let rtt = Duration::from_millis(17);
        let policer_ceiling = 12_320u64; // 10 packets @ 17 ms (~4 Mbps with Quinn's 1.25x pacer)
        let mut cc = RealtimeMediaController::new(t0, mtu as u16, INITIAL_WINDOW_BYTES);
        let mut now = t0;

        // First settle from 192 KiB down to the policer ceiling (initial ramp-down).
        for _ in 0..20 {
            now += rtt;
            let effective_send = cc.window().saturating_mul(125) / 100;
            let delivered = effective_send.min(policer_ceiling);
            let lost = effective_send.saturating_sub(policer_ceiling);
            cc.on_ack_sample(now, delivered, false, rtt, rtt, Duration::from_millis(14));
            cc.on_end_acks(now, cc.window(), false, None);
            if lost > 0 {
                cc.on_congestion_event(now, now, false, lost);
            }
        }

        // Now simulate 36 seconds of sustained bulk upload through the 12 KiB
        // shallow tail-drop policer with Quinn's hardcoded 1.25x pacer.
        let mut cong_events = 0u64;
        let mut total_sent = 0u64;
        let mut total_lost = 0u64;
        let steps = 36_000 / 17;
        for _ in 0..steps {
            now += rtt;
            let effective_send = cc.window().saturating_mul(125) / 100;
            let delivered = effective_send.min(policer_ceiling);
            let lost = effective_send.saturating_sub(policer_ceiling);
            total_sent += delivered + lost;
            total_lost += lost;
            cc.on_ack_sample(now, delivered, false, rtt, rtt, Duration::from_millis(14));
            cc.on_end_acks(now, cc.window(), false, None);
            if lost > 0 {
                cong_events += 1;
                cc.on_congestion_event(now, now, false, lost);
            }
        }
        let cong_per_sec = cong_events as f64 / 36.0;
        let loss_pct = (total_lost as f64 * 100.0) / total_sent.max(1) as f64;
        assert!(
            cong_per_sec < 1.0,
            "steady-state policer congestion events must be < 1.0/s (got {cong_per_sec:.2}/s, {cong_events} events)"
        );
        assert!(
            loss_pct < 1.5,
            "steady-state policer packet loss must be < 1.5% (got {loss_pct:.2}%)"
        );

        // Remove the policer (handover back to fast Wi-Fi): cwnd must recover
        // cleanly back to >= HEALTHY_FLOOR_BYTES within < 4 s.
        let handover_start = now;
        while now.saturating_duration_since(handover_start) < Duration::from_secs(4) {
            now += rtt;
            cc.on_ack_sample(now, cc.window(), false, rtt, rtt, Duration::from_millis(14));
            cc.on_end_acks(now, cc.window(), false, None);
        }
        assert!(
            cc.window() >= HEALTHY_FLOOR_BYTES,
            "handover from policer to clean Wi-Fi must reach HEALTHY_FLOOR_BYTES within 4 s (got {} KiB)",
            cc.window() / 1024
        );
        assert!(cc.policer_ssthresh.is_none());
    }
}
