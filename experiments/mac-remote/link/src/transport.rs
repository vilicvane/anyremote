use crate::identity::{Identity, SERVER_NAME};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};

pub const MEDIA_IN_FLIGHT: usize = 3;
pub const MEDIA_IN_FLIGHT_BYTES: usize = 20 * 1024 * 1024;
/// Retire media that cannot finish within the interactive transport budget.
/// This includes ACK time; it is not a frame batching interval.
pub const MEDIA_DEADLINE: Duration = Duration::from_millis(250);
pub const CONTROL_PRIORITY: i32 = 10;
pub const MEDIA_PRIORITY: i32 = -10;

/// One pending recovery notification, independent of the media queue. Producers
/// never wait for control traffic. While the bounded control outbox is full,
/// losses coalesce here rather than being dropped or spawning more tasks.
#[derive(Clone, Default)]
pub(crate) struct MediaLosses {
    pending: Arc<Mutex<Option<Value>>>,
    changed: Arc<Notify>,
}

impl MediaLosses {
    pub(crate) fn report(&self, source: &str, reason: &str, metadata: Option<&Value>) {
        let unknown = Value::Null;
        let meta = metadata.unwrap_or(&unknown);
        let codec = meta["codec"].as_str().or_else(|| {
            (meta["encoding"] == "experimental_full_frame_jpeg_quality_0.8").then_some("jpeg")
        });
        let mut loss = json!({
            "event":"media_loss", "source":source, "reason":reason, "lost_count":1,
            "seq":meta["seq"], "codec":codec, "generation":meta["generation"],
            "codec_generation":meta["codec_generation"], "codec_sequence":meta["codec_sequence"],
        });
        let mut pending = self.pending.lock().unwrap();
        if let Some(previous) = pending.take() {
            loss["lost_count"] = json!(previous["lost_count"].as_u64().unwrap().saturating_add(1));
            loss["seq"] = match (previous["seq"].as_u64(), loss["seq"].as_u64()) {
                (Some(left), Some(right)) => json!(left.max(right)),
                _ => Value::Null,
            };
            let same_codec_generation = previous["codec_generation"] == loss["codec_generation"];
            for key in ["codec", "generation", "codec_generation"] {
                if previous[key] != loss[key] {
                    loss[key] = Value::Null;
                }
            }
            loss["codec_sequence"] = if same_codec_generation {
                match (
                    previous["codec_sequence"].as_u64(),
                    loss["codec_sequence"].as_u64(),
                ) {
                    (Some(left), Some(right)) => json!(left.max(right)),
                    _ => Value::Null,
                }
            } else {
                Value::Null
            };
            if previous["source"] != loss["source"] {
                loss["source"] = json!("multiple");
            }
            if previous["reason"] != loss["reason"] {
                loss["reason"] = json!("coalesced media losses");
            }
        }
        *pending = Some(loss);
        drop(pending);
        self.changed.notify_one();
    }

    pub(crate) async fn forward(
        &self,
        outgoing: mpsc::Sender<Value>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        loop {
            self.changed.notified().await;
            // Reserve before taking the slot, so backpressure still coalesces
            // all reports into one notification including the last lost frame.
            let permit = outgoing
                .reserve()
                .await
                .context("media loss receiver closed")?;
            let loss = self.pending.lock().unwrap().take();
            if let Some(loss) = loss {
                permit.send(loss);
                if let Some(wake) = &wake {
                    wake();
                }
            }
        }
    }
}

/// Nanoseconds from this process's private monotonic origin. These values are
/// comparable within a process only until a ping establishes offset bounds.
pub fn monotonic_ns() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub fn clock_domain() -> &'static str {
    static DOMAIN: OnceLock<String> = OnceLock::new();
    DOMAIN.get_or_init(|| {
        format!(
            "rust-process-{}-{}-monotonic-ns",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    })
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ClockSample {
    pub client_send_ns: u64,
    pub server_receive_ns: u64,
    pub server_send_ns: u64,
    pub client_receive_ns: u64,
    /// Round trip excluding the measured server turnaround interval.
    pub rtt_ns: u64,
    /// Server clock minus client clock, bounded only by nonnegative path delays.
    /// No symmetric-path or synchronized-clock assumption is made.
    pub offset_lower_ns: i64,
    pub offset_upper_ns: i64,
}

impl ClockSample {
    pub fn new(
        client_send_ns: u64,
        server_receive_ns: u64,
        server_send_ns: u64,
        client_receive_ns: u64,
    ) -> Result<Self> {
        let total = client_receive_ns
            .checked_sub(client_send_ns)
            .context("client clock moved backwards")?;
        let processing = server_send_ns
            .checked_sub(server_receive_ns)
            .context("server clock moved backwards")?;
        let rtt_ns = total
            .checked_sub(processing)
            .context("server interval exceeds measured round trip")?;
        let offset_lower_ns =
            (i128::from(server_send_ns) - i128::from(client_receive_ns)).try_into()?;
        let offset_upper_ns =
            (i128::from(server_receive_ns) - i128::from(client_send_ns)).try_into()?;
        ensure!(
            offset_lower_ns <= offset_upper_ns,
            "invalid clock offset bounds"
        );
        Ok(Self {
            client_send_ns,
            server_receive_ns,
            server_send_ns,
            client_receive_ns,
            rtt_ns,
            offset_lower_ns,
            offset_upper_ns,
        })
    }
}

pub fn config() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams((MEDIA_IN_FLIGHT as u32).into())
        .send_window(8 * 1024 * 1024)
        .stream_receive_window((4u32 * 1024 * 1024).into())
        .receive_window((8u32 * 1024 * 1024).into())
        .datagram_receive_buffer_size(None)
        // Liveness recovery only; never a frame or input batching timer.
        .max_idle_timeout(Some(Duration::from_secs(12).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_secs(3)));
    Arc::new(config)
}

pub async fn connect(
    address: SocketAddr,
    identity: &Identity,
) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let bind = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut endpoint = quinn::Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(identity.client_config()?);
    let connection = tokio::time::timeout(
        Duration::from_secs(10),
        endpoint.connect(address, SERVER_NAME)?,
    )
    .await
    .context("QUIC handshake deadline")??;
    Ok((endpoint, connection))
}

pub struct CloseOnDrop(pub quinn::Connection);
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"experiment session ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loss_notifications_coalesce_until_control_capacity_is_available() {
        let losses = MediaLosses::default();
        let forwarder = losses.clone();
        let (outgoing, mut incoming) = mpsc::channel(1);
        outgoing.send(json!({"event":"occupied"})).await.unwrap();
        let task = tokio::spawn(async move { forwarder.forward(outgoing, None).await });
        for seq in 1..=1000 {
            losses.report("host_send", "deadline", Some(&json!({
                "seq":seq,"codec":"h264","generation":7,"codec_generation":3,"codec_sequence":seq
            })));
        }
        tokio::task::yield_now().await;
        assert_eq!(
            losses.pending.lock().unwrap().as_ref().unwrap()["lost_count"],
            1000
        );
        assert_eq!(incoming.recv().await.unwrap()["event"], "occupied");
        let loss = incoming.recv().await.unwrap();
        assert_eq!(loss["event"], "media_loss");
        assert_eq!(loss["seq"], 1000);
        assert_eq!(loss["lost_count"], 1000);
        assert_eq!(loss["codec"], "h264");
        assert!(incoming.try_recv().is_err());

        // A partial/invalid header must not disappear behind a later known
        // sequence that the viewer might otherwise dismiss as already shown.
        losses.report(
            "host_send",
            "deadline",
            Some(&json!({"seq":2,"codec":"h264","generation":7})),
        );
        losses.report("client_receive", "truncated header", None);
        losses.report(
            "host_send",
            "deadline",
            Some(&json!({"seq":3,"codec":"h264","generation":7})),
        );
        let loss = incoming.recv().await.unwrap();
        assert_eq!(loss["lost_count"], 3);
        assert_eq!(loss["source"], "multiple");
        assert!(loss["seq"].is_null());
        assert!(loss["codec"].is_null());
        assert!(loss["generation"].is_null());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}
