//! Deterministic UDP network emulator proxy (`UdpNetEm`) for QUIC.
//!
//! Sits transparently between a real `anyremote_session::Server` and client on
//! loopback UDP (`127.0.0.1`), reproducing real-world Tailscale/Wi-Fi/WAN path
//! characteristics without requiring administrator privileges or kernel drivers:
//! - Token-bucket bandwidth serialization + finite FIFO router queue (bufferbloat & tail-drop)
//! - Base propagation delay + per-packet jitter
//! - Periodic Wi-Fi scan / contention hold spikes (e.g. 60–110 ms bursts)
//! - Gilbert-Elliott 2-state correlated burst packet loss
//! - Controlled packet reordering

use anyhow::Result;
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct NetworkProfile {
    pub name: &'static str,
    /// One-way propagation delay (ms). Total clean RTT ~= 2 * base_one_way_ms.
    pub base_one_way_ms: u64,
    /// Uniform +/- jitter applied per packet (ms).
    pub jitter_ms: u64,
    /// Periodic Wi-Fi contention/scan stall interval (0 = disabled).
    pub spike_interval_ms: u64,
    /// Duration of each Wi-Fi hold spike (ms); packets arriving during the
    /// spike queue up and release together at the end of the spike.
    pub spike_duration_ms: u64,
    /// Downlink bottleneck bandwidth (Mbps).
    pub downlink_mbps: f64,
    /// Uplink bottleneck bandwidth (Mbps).
    pub uplink_mbps: f64,
    /// Finite router FIFO queue limit (bytes); excess packets are tail-dropped.
    pub queue_limit_bytes: usize,
    /// Target steady-state packet loss rate (0.0..1.0) under Gilbert-Elliott bursts.
    pub loss_rate: f64,
    /// Average correlated loss burst length in packets (>= 1.0).
    pub avg_burst_packets: f64,
    /// Probability of delaying a packet by `reorder_delay_ms` to induce out-of-order arrival.
    pub reorder_prob: f64,
    pub reorder_delay_ms: u64,
    /// Inter-packet gap (ms) above which an 802.11 station enters power-save (0 = disabled).
    pub idle_gap_threshold_ms: u64,
    /// Wake-up hold delay (ms) per direction when a packet wakes an idle Wi-Fi station.
    pub idle_wakeup_delay_ms: u64,
}

impl NetworkProfile {
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "lan-clean" => Some(Self::lan_clean()),
            "tailscale-wifi" => Some(Self::tailscale_wifi()),
            "tailscale-wifi-jitter" => Some(Self::tailscale_wifi_jitter()),
            "tailscale-wifi-airtime-cap" => Some(Self::tailscale_wifi_airtime_cap()),
            "tailscale-congested" => Some(Self::tailscale_congested()),
            "wan-lossy" => Some(Self::wan_lossy()),
            _ => None,
        }
    }

    pub fn all() -> Vec<Self> {
        vec![
            Self::lan_clean(),
            Self::tailscale_wifi(),
            Self::tailscale_wifi_jitter(),
            Self::tailscale_wifi_airtime_cap(),
            Self::tailscale_congested(),
            Self::wan_lossy(),
        ]
    }

    pub fn lan_clean() -> Self {
        Self {
            name: "lan-clean",
            base_one_way_ms: 1,
            jitter_ms: 0,
            spike_interval_ms: 0,
            spike_duration_ms: 0,
            downlink_mbps: 1000.0,
            uplink_mbps: 1000.0,
            queue_limit_bytes: 2 * 1024 * 1024,
            loss_rate: 0.0,
            avg_burst_packets: 1.0,
            reorder_prob: 0.0,
            reorder_delay_ms: 0,
            idle_gap_threshold_ms: 0,
            idle_wakeup_delay_ms: 0,
        }
    }

    /// Calibrated directly against Surface ARM64 <-> RTX 5090 host logs over
    /// Tailscale Wi-Fi (`min_rtt=6..10ms`, `0.30..0.35%` burst loss, periodic
    /// `80..120ms` Wi-Fi spikes, `cwnd=350KB..1MB`).
    pub fn tailscale_wifi() -> Self {
        Self {
            name: "tailscale-wifi",
            base_one_way_ms: 5,
            jitter_ms: 4,
            spike_interval_ms: 2_500,
            spike_duration_ms: 85,
            downlink_mbps: 120.0,
            uplink_mbps: 80.0,
            queue_limit_bytes: 512 * 1024,
            loss_rate: 0.0035,
            avg_burst_packets: 2.5,
            reorder_prob: 0.003,
            reorder_delay_ms: 10,
            idle_gap_threshold_ms: 0,
            idle_wakeup_delay_ms: 0,
        }
    }

    /// Calibrated directly against Surface ARM64 <-> RTX 5090 live logs
    /// (`run-1798316478412`): 5 ms base RTT with 802.11 idle power-save wake
    /// latency (~24 ms RTT during 10 FPS idle), routine 20–55 ms Wi-Fi
    /// contention bursts, 0.12% correlated burst loss, and 30 Mbps effective
    /// Wi-Fi airtime.
    pub fn tailscale_wifi_jitter() -> Self {
        Self {
            name: "tailscale-wifi-jitter",
            base_one_way_ms: 2,
            jitter_ms: 2,
            spike_interval_ms: 850,
            spike_duration_ms: 52,
            downlink_mbps: 30.0,
            uplink_mbps: 25.0,
            queue_limit_bytes: 256 * 1024,
            loss_rate: 0.0012,
            avg_burst_packets: 2.0,
            reorder_prob: 0.002,
            reorder_delay_ms: 8,
            idle_gap_threshold_ms: 45,
            idle_wakeup_delay_ms: 15,
        }
    }

    /// Low-RTT (6 ms), near-zero-loss (0.02%), deep-buffer (384 KiB) direct
    /// Tailscale Wi-Fi link airtime-capped at 15 Mbps (below NVENC's 28-42 Mbps
    /// active target) — reproduces the exact standing-queue bufferbloat regime
    /// observed in live Surface ARM64 scrolling logs (`run-1798309239407`).
    pub fn tailscale_wifi_airtime_cap() -> Self {
        Self {
            name: "tailscale-wifi-airtime-cap",
            base_one_way_ms: 3,
            jitter_ms: 3,
            spike_interval_ms: 2_500,
            spike_duration_ms: 70,
            downlink_mbps: 15.0,
            uplink_mbps: 15.0,
            queue_limit_bytes: 384 * 1024,
            loss_rate: 0.0002,
            avg_burst_packets: 1.5,
            reorder_prob: 0.002,
            reorder_delay_ms: 8,
            idle_gap_threshold_ms: 0,
            idle_wakeup_delay_ms: 0,
        }
    }

    /// Busy Tailscale Wi-Fi with tighter bandwidth cap, higher burst loss, and
    /// deeper periodic contention spikes.
    pub fn tailscale_congested() -> Self {
        Self {
            name: "tailscale-congested",
            base_one_way_ms: 9,
            jitter_ms: 8,
            spike_interval_ms: 2_000,
            spike_duration_ms: 110,
            downlink_mbps: 30.0,
            uplink_mbps: 20.0,
            queue_limit_bytes: 256 * 1024,
            loss_rate: 0.012,
            avg_burst_packets: 3.0,
            reorder_prob: 0.005,
            reorder_delay_ms: 14,
            idle_gap_threshold_ms: 0,
            idle_wakeup_delay_ms: 0,
        }
    }

    /// Remote WAN / hotel Wi-Fi / cellular link.
    pub fn wan_lossy() -> Self {
        Self {
            name: "wan-lossy",
            base_one_way_ms: 22,
            jitter_ms: 12,
            spike_interval_ms: 3_000,
            spike_duration_ms: 90,
            downlink_mbps: 15.0,
            uplink_mbps: 10.0,
            queue_limit_bytes: 192 * 1024,
            loss_rate: 0.025,
            avg_burst_packets: 3.0,
            reorder_prob: 0.01,
            reorder_delay_ms: 18,
            idle_gap_threshold_ms: 0,
            idle_wakeup_delay_ms: 0,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NetEmSnapshot {
    pub downlink_packets: u64,
    pub downlink_bytes: u64,
    pub downlink_dropped_loss: u64,
    pub downlink_dropped_queue: u64,
    pub downlink_reordered: u64,
    pub downlink_max_queue_bytes: u64,
    pub uplink_packets: u64,
    pub uplink_dropped: u64,
}

#[derive(Default)]
struct NetEmCounters {
    dl_packets: AtomicU64,
    dl_bytes: AtomicU64,
    dl_drop_loss: AtomicU64,
    dl_drop_queue: AtomicU64,
    dl_reordered: AtomicU64,
    dl_max_queue_bytes: AtomicU64,
    ul_packets: AtomicU64,
    ul_dropped: AtomicU64,
}

impl NetEmCounters {
    fn snapshot(&self) -> NetEmSnapshot {
        NetEmSnapshot {
            downlink_packets: self.dl_packets.load(Ordering::Relaxed),
            downlink_bytes: self.dl_bytes.load(Ordering::Relaxed),
            downlink_dropped_loss: self.dl_drop_loss.load(Ordering::Relaxed),
            downlink_dropped_queue: self.dl_drop_queue.load(Ordering::Relaxed),
            downlink_reordered: self.dl_reordered.load(Ordering::Relaxed),
            downlink_max_queue_bytes: self.dl_max_queue_bytes.load(Ordering::Relaxed),
            uplink_packets: self.ul_packets.load(Ordering::Relaxed),
            uplink_dropped: self.ul_dropped.load(Ordering::Relaxed),
        }
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

struct ScheduledPacket {
    deliver_at: Instant,
    seq: u64,
    target: SocketAddr,
    payload: Vec<u8>,
}

impl PartialEq for ScheduledPacket {
    fn eq(&self, other: &Self) -> bool {
        self.deliver_at == other.deliver_at && self.seq == other.seq
    }
}
impl Eq for ScheduledPacket {}
impl PartialOrd for ScheduledPacket {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ScheduledPacket {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deliver_at
            .cmp(&other.deliver_at)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct LinkImpairment {
    started_at: Instant,
    rng: SplitMix64,
    bps: f64,
    queue_limit_bytes: usize,
    base_one_way: Duration,
    jitter_ms: u64,
    spike_interval_ms: u64,
    spike_duration_ms: u64,
    p_good_to_bad: f64,
    p_bad_to_good: f64,
    bad_loss_prob: f64,
    in_bad_state: bool,
    reorder_prob: f64,
    reorder_delay: Duration,
    idle_gap_threshold: Duration,
    idle_wakeup_delay: Duration,
    last_arrival: Instant,
    awake_at: Instant,
    drain_at: Instant,
    last_fifo_deliver: Instant,
}

impl LinkImpairment {
    fn new(profile: NetworkProfile, is_downlink: bool, seed: u64, now: Instant) -> Self {
        let mbps = if is_downlink {
            profile.downlink_mbps
        } else {
            profile.uplink_mbps
        };
        // Gilbert-Elliott calibration: in Bad state drop `bad_loss_prob = 0.8`
        // (or 1.0 when burst == 1), choosing p_g2b so steady-state loss equals
        // `profile.loss_rate` and mean bad sojourn equals `avg_burst_packets`.
        let bad_loss_prob = if profile.avg_burst_packets <= 1.05 {
            1.0
        } else {
            0.85
        };
        let p_bad_to_good = (1.0 / profile.avg_burst_packets.max(1.0)).clamp(0.05, 1.0);
        let p_bad_target = (profile.loss_rate / bad_loss_prob).clamp(0.0, 0.95);
        let p_good_to_bad = if p_bad_target <= 0.0 {
            0.0
        } else {
            (p_bad_target * p_bad_to_good / (1.0 - p_bad_target)).clamp(0.0, 1.0)
        };
        Self {
            started_at: now,
            rng: SplitMix64::new(seed),
            bps: (mbps * 1_000_000.0).max(100_000.0),
            queue_limit_bytes: profile.queue_limit_bytes,
            base_one_way: Duration::from_millis(profile.base_one_way_ms),
            jitter_ms: profile.jitter_ms,
            spike_interval_ms: profile.spike_interval_ms,
            spike_duration_ms: profile.spike_duration_ms,
            p_good_to_bad,
            p_bad_to_good,
            bad_loss_prob,
            in_bad_state: false,
            reorder_prob: profile.reorder_prob,
            reorder_delay: Duration::from_millis(profile.reorder_delay_ms),
            idle_gap_threshold: Duration::from_millis(profile.idle_gap_threshold_ms),
            idle_wakeup_delay: Duration::from_millis(profile.idle_wakeup_delay_ms),
            last_arrival: now,
            awake_at: now,
            drain_at: now,
            last_fifo_deliver: now,
        }
    }

    fn process(&mut self, now: Instant, bytes: usize) -> ProcessOutcome {
        // 0. 802.11 power-save wake-up delay after an idle inter-packet gap.
        let idle_hold = if !self.idle_wakeup_delay.is_zero() && !self.idle_gap_threshold.is_zero() {
            if now.saturating_duration_since(self.last_arrival) >= self.idle_gap_threshold {
                self.awake_at = now + self.idle_wakeup_delay;
            }
            self.last_arrival = now;
            self.awake_at.saturating_duration_since(now)
        } else {
            Duration::ZERO
        };

        // 1. Correlated Gilbert-Elliott burst loss.
        if self.p_good_to_bad > 0.0 {
            if self.in_bad_state {
                if self.rng.next_f64() < self.p_bad_to_good {
                    self.in_bad_state = false;
                }
            } else if self.rng.next_f64() < self.p_good_to_bad {
                self.in_bad_state = true;
            }
            if self.in_bad_state && self.rng.next_f64() < self.bad_loss_prob {
                return ProcessOutcome::DroppedLoss;
            }
        }

        // 2. Finite FIFO bottleneck queue + serialization delay.
        let backlog_secs = self.drain_at.saturating_duration_since(now).as_secs_f64();
        let queued_bytes = (backlog_secs * self.bps / 8.0) as usize;
        if queued_bytes.saturating_add(bytes) > self.queue_limit_bytes {
            return ProcessOutcome::DroppedQueue;
        }
        let ser_secs = (bytes as f64 * 8.0) / self.bps;
        let start = self.drain_at.max(now);
        let tx_done = start + Duration::from_secs_f64(ser_secs);
        self.drain_at = tx_done;
        let new_queued = queued_bytes.saturating_add(bytes) as u64;

        // 3. Base propagation delay + per-packet jitter.
        let jitter = if self.jitter_ms > 0 {
            Duration::from_micros((self.rng.next_f64() * (self.jitter_ms as f64 * 1000.0)) as u64)
        } else {
            Duration::ZERO
        };

        // 4. Periodic Wi-Fi contention/scan hold spike (releases queued packets together).
        let spike_hold = if self.spike_interval_ms > 0 && self.spike_duration_ms > 0 {
            let elapsed_ms = now.saturating_duration_since(self.started_at).as_millis() as u64;
            let phase = elapsed_ms % self.spike_interval_ms;
            if elapsed_ms >= 500 && phase < self.spike_duration_ms {
                Duration::from_millis(self.spike_duration_ms - phase)
            } else {
                Duration::ZERO
            }
        } else {
            Duration::ZERO
        };

        // 5. Preserve real Wi-Fi/WireGuard FIFO ordering for normal packets so
        //    per-packet jitter models variable queueing without spuriously
        //    reordering every packet past QUIC's kPacketThreshold=3. Only packets
        //    selected by `reorder_prob` arrive out of order.
        let fifo_deliver = (tx_done + self.base_one_way + jitter + spike_hold + idle_hold)
            .max(self.last_fifo_deliver);
        self.last_fifo_deliver = fifo_deliver;

        let mut reordered = false;
        let deliver_at = if self.reorder_prob > 0.0 && self.rng.next_f64() < self.reorder_prob {
            reordered = true;
            fifo_deliver + self.reorder_delay
        } else {
            fifo_deliver
        };

        ProcessOutcome::Deliver {
            deliver_at,
            reordered,
            queued_bytes: new_queued,
        }
    }
}

enum ProcessOutcome {
    DroppedLoss,
    DroppedQueue,
    Deliver {
        deliver_at: Instant,
        reordered: bool,
        queued_bytes: u64,
    },
}

pub struct UdpNetEm {
    client_facing_addr: SocketAddr,
    counters: Arc<NetEmCounters>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

fn bind_large_udp() -> Result<UdpSocket> {
    let addr: SocketAddr = "127.0.0.1:0".parse()?;
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

impl UdpNetEm {
    pub async fn start(
        server_addr: SocketAddr,
        profile: NetworkProfile,
        seed: u64,
    ) -> Result<Self> {
        let client_sock = Arc::new(bind_large_udp()?);
        let server_sock = Arc::new(bind_large_udp()?);
        let client_facing_addr = client_sock.local_addr()?;
        let counters = Arc::new(NetEmCounters::default());
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let task_counters = Arc::clone(&counters);

        let task = tokio::spawn(async move {
            let now = Instant::now();
            let mut dl_impair = LinkImpairment::new(profile, true, seed ^ 0xA5A5_5A5A, now);
            let mut ul_impair = LinkImpairment::new(profile, false, seed ^ 0x5A5A_A5A5, now);
            let mut dl_heap: BinaryHeap<Reverse<ScheduledPacket>> = BinaryHeap::new();
            let mut ul_heap: BinaryHeap<Reverse<ScheduledPacket>> = BinaryHeap::new();
            let mut client_peer: Option<SocketAddr> = None;
            let mut c_buf = vec![0u8; 65536];
            let mut s_buf = vec![0u8; 65536];
            let mut seq = 0u64;

            loop {
                // Flush any packets already due before waiting.
                let now = Instant::now();
                while dl_heap
                    .peek()
                    .is_some_and(|Reverse(p)| p.deliver_at <= now)
                {
                    let Reverse(pkt) = dl_heap.pop().unwrap();
                    let _ = client_sock.send_to(&pkt.payload, pkt.target).await;
                }
                while ul_heap
                    .peek()
                    .is_some_and(|Reverse(p)| p.deliver_at <= now)
                {
                    let Reverse(pkt) = ul_heap.pop().unwrap();
                    let _ = server_sock.send_to(&pkt.payload, pkt.target).await;
                }

                let next_due = match (dl_heap.peek(), ul_heap.peek()) {
                    (Some(Reverse(a)), Some(Reverse(b))) => Some(a.deliver_at.min(b.deliver_at)),
                    (Some(Reverse(a)), None) => Some(a.deliver_at),
                    (None, Some(Reverse(b))) => Some(b.deliver_at),
                    (None, None) => None,
                };

                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    _ = async {
                        match next_due {
                            Some(at) => tokio::time::sleep_until(at.into()).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                    recv = client_sock.recv_from(&mut c_buf) => {
                        let Ok((len, from)) = recv else { break };
                        client_peer = Some(from);
                        let now = Instant::now();
                        task_counters.ul_packets.fetch_add(1, Ordering::Relaxed);
                        match ul_impair.process(now, len) {
                            ProcessOutcome::DroppedLoss | ProcessOutcome::DroppedQueue => {
                                task_counters.ul_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            ProcessOutcome::Deliver { deliver_at, .. } => {
                                if deliver_at <= now {
                                    let _ = server_sock.send_to(&c_buf[..len], server_addr).await;
                                } else {
                                    seq = seq.wrapping_add(1);
                                    ul_heap.push(Reverse(ScheduledPacket {
                                        deliver_at,
                                        seq,
                                        target: server_addr,
                                        payload: c_buf[..len].to_vec(),
                                    }));
                                }
                            }
                        }
                    }
                    recv = server_sock.recv_from(&mut s_buf) => {
                        let Ok((len, _)) = recv else { break };
                        let Some(target) = client_peer else { continue };
                        let now = Instant::now();
                        task_counters.dl_packets.fetch_add(1, Ordering::Relaxed);
                        task_counters.dl_bytes.fetch_add(len as u64, Ordering::Relaxed);
                        match dl_impair.process(now, len) {
                            ProcessOutcome::DroppedLoss => {
                                task_counters.dl_drop_loss.fetch_add(1, Ordering::Relaxed);
                            }
                            ProcessOutcome::DroppedQueue => {
                                task_counters.dl_drop_queue.fetch_add(1, Ordering::Relaxed);
                            }
                            ProcessOutcome::Deliver { deliver_at, reordered, queued_bytes } => {
                                if reordered {
                                    task_counters.dl_reordered.fetch_add(1, Ordering::Relaxed);
                                }
                                task_counters.dl_max_queue_bytes.fetch_max(queued_bytes, Ordering::Relaxed);
                                if deliver_at <= now {
                                    let _ = client_sock.send_to(&s_buf[..len], target).await;
                                } else {
                                    seq = seq.wrapping_add(1);
                                    dl_heap.push(Reverse(ScheduledPacket {
                                        deliver_at,
                                        seq,
                                        target,
                                        payload: s_buf[..len].to_vec(),
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            client_facing_addr,
            counters,
            stop: Some(stop_tx),
            task: Some(task),
        })
    }

    pub fn client_addr(&self) -> SocketAddr {
        self.client_facing_addr
    }

    pub async fn stop(mut self) -> NetEmSnapshot {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.counters.snapshot()
    }
}
