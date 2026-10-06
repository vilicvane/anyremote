//! Bounded UDP impairment harness for the real demo, without decrypting QUIC.
//! Deadlines simulate propagation/serialization; no application pacing is added.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::Serialize;
use std::{cmp::Reverse, collections::BinaryHeap, net::SocketAddr, path::PathBuf, time::Duration};
use tokio::{net::UdpSocket, time::Instant};

#[derive(Debug, Clone, Parser, Serialize)]
struct Args {
    #[arg(long)]
    target: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:0")]
    bind: SocketAddr,
    #[arg(long, default_value_t = 0)]
    delay_ms: u32,
    #[arg(long, default_value_t = 0)]
    jitter_ms: u32,
    /// Allow independent packet jitter to reorder delivery. Normally order is preserved.
    #[arg(long)]
    reorder: bool,
    /// Independent packet loss in ten-thousandths, in each direction.
    #[arg(long, default_value_t = 0)]
    loss_permyriad: u32,
    /// Each direction has this independent capacity; zero means unlimited.
    #[arg(long, default_value_t = 0)]
    bandwidth_kbps: u32,
    #[arg(long, default_value_t = 200)]
    queue_ms: u32,
    #[arg(long, default_value_t = 120)]
    seconds: u32,
    #[arg(long, default_value_t = 14791)]
    seed: u64,
    #[arg(long)]
    out: PathBuf,
    /// Stdin b/r blackholes/resumes packets; EOF or another byte stops it.
    #[arg(long)]
    stop_on_stdin: bool,
}

#[derive(Default, Serialize)]
struct Stats {
    received_packets: u64,
    received_bytes: u64,
    forwarded_packets: u64,
    forwarded_bytes: u64,
    random_drops: u64,
    queue_drops: u64,
    reordered_packets: u64,
    max_queued_packets: usize,
    max_queued_bytes: usize,
    max_delay_us: u64,
    total_delay_us: u64,
}

// Deadline, stable tie breaker, arrival time, and the original UDP payload.
type ScheduledPacket = Reverse<(Instant, u64, Instant, Vec<u8>)>;

struct Path {
    settings: Args,
    rng: u64,
    next_tx: Instant,
    last_due: Instant,
    pending: BinaryHeap<ScheduledPacket>,
    queued_bytes: usize,
    last_forwarded: u64,
    stats: Stats,
}

impl Path {
    fn discard(&mut self, now: Instant) -> usize {
        let count = self.pending.len();
        self.pending.clear();
        self.queued_bytes = 0;
        self.next_tx = now;
        self.last_due = now;
        count
    }
    fn new(settings: Args, now: Instant, seed: u64) -> Self {
        Self {
            settings,
            rng: seed.max(1),
            next_tx: now,
            last_due: now,
            pending: BinaryHeap::new(),
            queued_bytes: 0,
            last_forwarded: 0,
            stats: Stats::default(),
        }
    }
    fn random(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }
    fn enqueue(&mut self, now: Instant, bytes: &[u8]) {
        self.stats.received_packets += 1;
        self.stats.received_bytes += bytes.len() as u64;
        if self.random() % 10_000 < self.settings.loss_permyriad as u64 {
            self.stats.random_drops += 1;
            return;
        }
        let serialized = if self.settings.bandwidth_kbps == 0 {
            now
        } else {
            self.next_tx.max(now)
                + Duration::from_nanos(
                    (bytes.len() as u64 * 8_000_000).div_ceil(self.settings.bandwidth_kbps as u64),
                )
        };
        if serialized.duration_since(now) > Duration::from_millis(self.settings.queue_ms as u64)
            || self.pending.len() >= 8192
            || self.queued_bytes + bytes.len() > 4 * 1024 * 1024
        {
            self.stats.queue_drops += 1;
            return;
        }
        let jitter = self.settings.jitter_ms as i64;
        let delay = self.settings.delay_ms as i64
            + (self.random() % (2 * jitter + 1) as u64) as i64
            - jitter;
        let due = serialized + Duration::from_millis(delay as u64);
        let due = if self.settings.reorder {
            due
        } else {
            due.max(self.last_due)
        };
        self.last_due = due;
        self.next_tx = serialized;
        self.queued_bytes += bytes.len();
        self.pending.push(Reverse((
            due,
            self.stats.received_packets,
            now,
            bytes.to_vec(),
        )));
        self.stats.max_queued_packets = self.stats.max_queued_packets.max(self.pending.len());
        self.stats.max_queued_bytes = self.stats.max_queued_bytes.max(self.queued_bytes);
    }
    fn deadline(&self) -> Option<Instant> {
        self.pending.peek().map(|r| r.0.0)
    }
    fn take(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.deadline()? > now {
            return None;
        }
        let Reverse((_, sequence, received, bytes)) = self.pending.pop()?;
        self.queued_bytes -= bytes.len();
        let delay = now.duration_since(received).as_micros() as u64;
        self.stats.max_delay_us = self.stats.max_delay_us.max(delay);
        self.stats.total_delay_us += delay;
        self.stats.forwarded_packets += 1;
        self.stats.forwarded_bytes += bytes.len() as u64;
        if sequence < self.last_forwarded {
            self.stats.reordered_packets += 1;
        }
        self.last_forwarded = self.last_forwarded.max(sequence);
        Some(bytes)
    }
}

async fn due(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.bind.ip().is_loopback() && args.bind.is_ipv4() && args.target.is_ipv4(),
        "IPv4 loopback client listener required"
    );
    ensure!(
        args.target.port() != 0 && args.target.ip() != std::net::Ipv4Addr::UNSPECIFIED,
        "Concrete server address required"
    );
    ensure!(
        args.delay_ms <= 2000 && args.jitter_ms <= args.delay_ms && args.loss_permyriad <= 5000,
        "Invalid impairment bounds"
    );
    ensure!(
        (1..=3600).contains(&args.seconds) && (1..=2000).contains(&args.queue_ms),
        "Invalid time bounds"
    );
    std::fs::create_dir(&args.out).context("Fresh output directory required")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(args))
}

async fn run(args: Args) -> Result<()> {
    let (stop_tx, mut stop_rx) = tokio::sync::mpsc::channel(8);
    if args.stop_on_stdin {
        std::thread::spawn(move || {
            use std::io::Read;
            loop {
                let mut b = [0];
                let command = match std::io::stdin().read(&mut b) {
                    Ok(1) => b[0],
                    _ => 0,
                };
                if stop_tx.blocking_send(command).is_err() || !matches!(command, b'b' | b'r') {
                    break;
                }
            }
        });
    }
    let front = UdpSocket::bind(args.bind).await?;
    let back = UdpSocket::bind("0.0.0.0:0").await?;
    back.connect(args.target).await?;
    let start = Instant::now();
    let end = start + Duration::from_secs(args.seconds as u64);
    let mut up = Path::new(args.clone(), start, args.seed);
    let mut down = Path::new(args.clone(), start, args.seed ^ 0x5a5a_4e45_5457_4f52);
    let mut peer = None;
    let mut ignored_peers = 0u64;
    let mut client_port_unreachable = 0u64;
    let mut blackout = false;
    let mut blackout_drops = 0u64;
    let mut from_client = vec![0u8; 65536];
    let mut from_server = vec![0u8; 65536];
    let ready = serde_json::json!({"pid":std::process::id(),"connect":front.local_addr()?.to_string(),"settings":args});
    std::fs::write(
        args.out.join("ready.pending"),
        serde_json::to_vec_pretty(&ready)?,
    )?;
    std::fs::rename(args.out.join("ready.pending"), args.out.join("ready.json"))?;
    let outcome: Result<()> = async {
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(end) => break,
                command = stop_rx.recv(), if args.stop_on_stdin => {
                    match command {Some(b'b')=>{blackout=true;let now=Instant::now();blackout_drops+=(up.discard(now)+down.discard(now)) as u64;},Some(b'r')=>blackout=false,_=>break}
                },
                r = front.recv_from(&mut from_client) => {
                    let (len, source) = match r {
                        // Windows reports a late ICMP port-unreachable after
                        // the client closes. It is not a QUIC forwarding fault.
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => { client_port_unreachable += 1; continue; }
                        other => other?,
                    };
                    if let Some(known) = peer {if known != source {ignored_peers+=1;continue;}}
                    else {peer=Some(source);}
                    if blackout {blackout_drops+=1;}else{up.enqueue(Instant::now(), &from_client[..len]);}
                }
                r = back.recv(&mut from_server), if peer.is_some() => {
                    let len = r?; if blackout {blackout_drops+=1;}else{down.enqueue(Instant::now(), &from_server[..len]);}
                }
                _ = due(up.deadline()) => {
                    while let Some(bytes) = up.take(Instant::now()) {ensure!(back.send(&bytes).await? == bytes.len(), "Partial UDP send");}
                }
                _ = due(down.deadline()) => {
                    while let Some(bytes) = down.take(Instant::now()) {ensure!(front.send_to(&bytes, peer.context("Missing client")?).await? == bytes.len(), "Partial UDP send");}
                }
            }
        }
        Ok(())
    }.await;
    let result = serde_json::json!({"success":outcome.is_ok(),"error":outcome.as_ref().err().map(|e|format!("{e:#}")),"elapsed_seconds":start.elapsed().as_secs_f64(),"settings":args,"up":up.stats,"down":down.stats,"pending_up":up.pending.len(),"pending_down":down.pending.len(),"ignored_peers":ignored_peers,"client_port_unreachable":client_port_unreachable,"blackout_drops":blackout_drops});
    std::fs::write(
        args.out.join("result.json"),
        serde_json::to_vec_pretty(&result)?,
    )?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Args {
        Args::parse_from(["proxy", "--target", "127.0.0.1:9999", "--out", "unused"])
    }
    #[test]
    fn propagation_and_serialization_are_applied_once_per_direction() {
        let now = Instant::now();
        let mut a = config();
        a.delay_ms = 20;
        a.bandwidth_kbps = 800;
        let mut p = Path::new(a, now, 1);
        p.enqueue(now, &[1; 1000]);
        p.enqueue(now, &[2; 1000]);
        assert!(p.take(now + Duration::from_millis(29)).is_none());
        assert_eq!(p.take(now + Duration::from_millis(30)), Some(vec![1; 1000]));
        assert!(p.take(now + Duration::from_millis(39)).is_none());
        assert_eq!(p.take(now + Duration::from_millis(40)), Some(vec![2; 1000]));
    }
    #[test]
    fn dropped_packet_does_not_consume_serialization_budget() {
        let now = Instant::now();
        let mut a = config();
        a.bandwidth_kbps = 800;
        a.queue_ms = 10;
        let mut p = Path::new(a, now, 1);
        p.enqueue(now, &[1; 1000]);
        p.enqueue(now, &[2; 1000]);
        assert_eq!(p.stats.queue_drops, 1);
        p.enqueue(now + Duration::from_millis(10), &[3; 1000]);
        assert_eq!(p.stats.queue_drops, 1);
        assert_eq!(p.take(now + Duration::from_millis(20)), Some(vec![1; 1000]));
        assert_eq!(p.take(now + Duration::from_millis(20)), Some(vec![3; 1000]));
    }
    #[test]
    fn jitter_reorders_by_deadline_and_loss_is_repeatable() {
        let now = Instant::now();
        let mut a = config();
        a.delay_ms = 20;
        a.jitter_ms = 15;
        a.loss_permyriad = 1000;
        a.reorder = true;
        let mut x = Path::new(a.clone(), now, 37);
        let mut y = Path::new(a, now, 37);
        for i in 0..1000u32 {
            x.enqueue(now, &i.to_le_bytes());
            y.enqueue(now, &i.to_le_bytes());
        }
        assert_eq!(x.stats.random_drops, y.stats.random_drops);
        assert!(x.stats.random_drops > 0);
        for ms in 0..=40 {
            let t = now + Duration::from_millis(ms);
            loop {
                let a = x.take(t);
                let b = y.take(t);
                assert_eq!(a, b);
                if a.is_none() {
                    break;
                }
            }
        }
        assert!(x.pending.is_empty());
        assert!(x.stats.reordered_packets > 0);
        assert_eq!(x.stats.forwarded_packets + x.stats.random_drops, 1000);
    }
    #[test]
    fn ordinary_jitter_preserves_packet_order() {
        let now = Instant::now();
        let mut a = config();
        a.delay_ms = 20;
        a.jitter_ms = 15;
        let mut path = Path::new(a, now, 37);
        for i in 0..1000u32 {
            path.enqueue(now, &i.to_le_bytes());
        }
        for i in 0..1000u32 {
            assert_eq!(
                path.take(now + Duration::from_millis(35)),
                Some(i.to_le_bytes().to_vec())
            );
        }
        assert_eq!(path.stats.reordered_packets, 0);
    }
}
