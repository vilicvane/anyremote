use crate::{
    framing::{self, Frame},
    identity::Identity,
    transport,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{mpsc, watch},
    task::JoinSet,
};

pub type Wake = Arc<dyn Fn() + Send + Sync>;

// This origin is assigned only after the local ordered receiver invalidates
// the queue. The control reader strips it from every remote message.
const LOCAL_APPLIED_MEDIA_LOSS_SOURCE: &str = "client_receive_applied";

#[path = "client_queue.rs"]
pub(crate) mod video_queue;
use video_queue::VideoQueue;

pub struct Client {
    pub events: mpsc::Receiver<Value>,
    pub frames: watch::Receiver<Option<Arc<Frame>>>,
    pub(crate) video_queue: Option<Arc<VideoQueue>>,
    requests: mpsc::Sender<Value>,
    connection: quinn::Connection,
    received_frames: Arc<AtomicU64>,
    _endpoint: quinn::Endpoint,
}

impl Client {
    pub async fn connect(address: SocketAddr, identity: &Identity, wake: Wake) -> Result<Self> {
        Self::connect_with_queue(address, identity, wake, None).await
    }

    /// The H264 viewer uses an ordered, bounded queue consumed directly by its
    /// decoder. CLI measurement and the JPEG viewer retain latest-frame delivery.
    pub(crate) async fn connect_video(
        address: SocketAddr,
        identity: &Identity,
        wake: Wake,
    ) -> Result<Self> {
        Self::connect_with_queue(address, identity, wake, Some(Arc::default())).await
    }

    async fn connect_with_queue(
        address: SocketAddr,
        identity: &Identity,
        wake: Wake,
        video_queue: Option<Arc<VideoQueue>>,
    ) -> Result<Self> {
        let (endpoint, connection) = transport::connect(address, identity).await?;
        let guard = transport::CloseOnDrop(connection.clone());
        let (mut send, mut recv) =
            tokio::time::timeout(Duration::from_secs(10), connection.open_bi()).await??;
        send.set_priority(transport::CONTROL_PRIORITY)?;
        framing::write_json(
            &mut send,
            &json!({"type":"hello","protocol":"anyremote-mac-lab","version":1}),
        )
        .await?;
        let ready =
            tokio::time::timeout(Duration::from_secs(10), framing::read_json(&mut recv)).await??;
        ensure!(
            ready["event"] == "link_ready",
            "host rejected connection: {ready}"
        );
        let (request_tx, mut request_rx) = mpsc::channel::<Value>(64);
        let (event_tx, event_rx) = mpsc::channel::<Value>(128);
        let (frame_tx, frame_rx) = watch::channel(None);
        event_tx.send(ready).await?;
        let media_connection = connection.clone();
        let received_frames = Arc::new(AtomicU64::new(0));
        let media_count = received_frames.clone();
        let media_losses = transport::MediaLosses::default();
        let ping_times = Arc::new(Mutex::new(BTreeMap::<u64, u64>::new()));
        let sent_pings = ping_times.clone();
        let media_queue = video_queue.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let mut tasks = JoinSet::<Result<()>>::new();
            tasks.spawn(async move {
                while let Some(mut request) = request_rx.recv().await {
                    framing::validate_request(&request)?;
                    if request["op"] == "ping" {
                        let id = request["id"].as_u64().unwrap();
                        let sent = transport::monotonic_ns();
                        {
                            let mut pending = sent_pings.lock().unwrap();
                            ensure!(
                                pending.len() < 64 && !pending.contains_key(&id),
                                "ping request window exceeded or duplicate id"
                            );
                            pending.insert(id, sent);
                        }
                        request["client_send_ns"] = json!(sent);
                        request["client_clock_domain"] = json!(transport::clock_domain());
                    }
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        framing::write_json(&mut send, &request),
                    )
                    .await??;
                }
                Ok(())
            });
            let reader_events = event_tx.clone();
            let reader_wake = wake.clone();
            tasks.spawn(async move {
                let mut reader = BufReader::new(recv);
                loop {
                    let mut value = framing::read_json(&mut reader).await?;
                    if value["source"] == LOCAL_APPLIED_MEDIA_LOSS_SOURCE {
                        value["source"] = json!("remote_control");
                    }
                    let received = transport::monotonic_ns();
                    if value["result"]["type"] == "pong" {
                        // Clock bounds are computed locally, never accepted
                        // from an unsolicited or malformed peer response.
                        if let Some(result) = value["result"].as_object_mut() {
                            result.remove("clock_sample");
                            result.remove("clock_sample_error");
                        }
                        let id = value["id"].as_u64();
                        let sent = id.and_then(|id| ping_times.lock().unwrap().remove(&id));
                        let sample = (|| -> Result<transport::ClockSample> {
                            let sent = sent.context("pong has no matching outstanding ping")?;
                            ensure!(
                                value["result"]["client_send_ns"].as_u64() == Some(sent),
                                "pong does not echo the matched send time"
                            );
                            transport::ClockSample::new(
                                sent,
                                value["result"]["server_receive_ns"]
                                    .as_u64()
                                    .context("pong missing receive timestamp")?,
                                value["result"]["server_send_ns"]
                                    .as_u64()
                                    .context("pong missing send timestamp")?,
                                received,
                            )
                        })();
                        value["result"]["client_receive_ns"] = json!(received);
                        value["result"]["client_clock_domain"] = json!(transport::clock_domain());
                        match sample {
                            Ok(sample) => {
                                value["result"]["clock_sample"] = serde_json::to_value(sample)?
                            }
                            Err(error) => {
                                value["result"]["clock_sample_error"] = json!(error.to_string())
                            }
                        }
                    }
                    reader_events
                        .send(value)
                        .await
                        .context("client event receiver closed")?;
                    reader_wake();
                }
            });
            let media_wake = wake.clone();
            let loss_reports = media_losses.clone();
            let loss_events = event_tx.clone();
            let loss_wake = wake.clone();
            tasks.spawn(async move { loss_reports.forward(loss_events, Some(loss_wake)).await });
            tasks.spawn(receive_media(
                media_connection,
                frame_tx,
                media_count,
                media_wake,
                media_losses,
                media_queue,
            ));
            let reason = match tasks.join_next().await {
                Some(Ok(Err(error))) => format!("{error:#}"),
                Some(Err(error)) => error.to_string(),
                _ => "client closed".to_owned(),
            };
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
            let _ = event_tx.try_send(json!({"event":"link_closed","reason":reason}));
            wake();
        });
        Ok(Self {
            events: event_rx,
            frames: frame_rx,
            video_queue,
            requests: request_tx,
            connection,
            received_frames,
            _endpoint: endpoint,
        })
    }

    /// The reply arrives on `events` with result.type="pong". Only matched,
    /// valid timestamps produce result.clock_sample; measurement is at the
    /// transport writer/reader, excluding the caller's scheduling delay.
    pub fn ping(&self, id: u64) -> Result<()> {
        self.send(json!({"id":id,"op":"ping"}))
    }

    pub fn send(&self, request: Value) -> Result<()> {
        framing::validate_request(&request)?;
        if let Err(error) = self.requests.try_send(request) {
            // Dropping an input UP is unsafe. Closing causes native session release.
            self.close();
            return Err(error.into());
        }
        Ok(())
    }
    pub fn close(&self) {
        self.connection
            .close(0u32.into(), b"client closed; release native input");
    }
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }
    /// Fully received, validated records, including frames replaced before display.
    pub fn received_frame_count(&self) -> u64 {
        self.received_frames.load(Ordering::Relaxed)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

async fn receive_media(
    connection: quinn::Connection,
    frame_tx: watch::Sender<Option<Arc<Frame>>>,
    received: Arc<AtomicU64>,
    wake: Wake,
    losses: transport::MediaLosses,
    video_queue: Option<Arc<VideoQueue>>,
) -> Result<()> {
    if let Some(queue) = video_queue {
        // The host opens H264 streams in AU order. Finish reading each before
        // accepting the next, rather than publishing whichever read wins.
        let mut published_sequence = 0;
        loop {
            let stream = connection.accept_uni().await?;
            let Some(frame) = receive_frame(stream, &losses, Some(&queue)).await else {
                continue;
            };
            ensure!(frame.codec() == "h264", "video viewer requires H264 media");
            received.fetch_add(1, Ordering::Relaxed);
            let sequence = frame.meta["seq"].as_u64().unwrap();
            if sequence <= published_sequence {
                println!(
                    "{}",
                    json!({"event":"client_media_stale_discarded","seq":sequence,
                    "published_seq":published_sequence,"codec_sequence":frame.meta["codec_sequence"],
                    "is_keyframe":frame.meta["is_keyframe"]})
                );
                continue;
            }
            published_sequence = sequence;
            // Normal input wakes only its sole decoder. Wake the UI here only
            // for a coalesced loss notice, including when no frame can decode.
            if queue.push(Arc::new(frame)) {
                wake();
            }
        }
    }
    let mut readers = JoinSet::<Result<Option<Frame>>>::new();
    let mut published_sequence = 0;
    loop {
        tokio::select! {
            incoming = connection.accept_uni(), if readers.len() < transport::MEDIA_IN_FLIGHT => {
                let stream = incoming?;
                let losses = losses.clone();
                readers.spawn(async move {
                    Ok(receive_frame(stream, &losses, None).await)
                });
            }
            finished = readers.join_next(), if !readers.is_empty() => {
                if let Some(frame) = finished.context("media receiver task set ended")??? {
                    received.fetch_add(1, Ordering::Relaxed);
                    let sequence = frame.meta["seq"].as_u64().unwrap();
                    if sequence > published_sequence {
                        published_sequence = sequence;
                        frame_tx.send_replace(Some(Arc::new(frame)));
                        wake();
                    } else {
                        println!("{}", json!({"event":"client_media_late_discarded","seq":sequence,"published_seq":published_sequence,"client_ns":transport::monotonic_ns(),"clock_domain":transport::clock_domain()}));
                        losses.report("client_receive", "late completed frame", Some(&frame.meta));
                    }
                }
            }
            error = connection.closed() => return Err(error.into()),
        }
    }
}

async fn receive_frame(
    stream: quinn::RecvStream,
    losses: &transport::MediaLosses,
    video_queue: Option<&VideoQueue>,
) -> Option<Frame> {
    let ordered_h264 = video_queue.is_some();
    let mut stream = BufReader::new(stream);
    let mut received_meta = None;
    let read = async {
        if ordered_h264 {
            // No idle deadline. Once the AU begins, include its trailing FIN in
            // the formal receiver's 10-second completion budget.
            ensure!(!stream.fill_buf().await?.is_empty(), "empty media stream");
        }
        let duration = if ordered_h264 {
            Duration::from_secs(10)
        } else {
            transport::MEDIA_DEADLINE * 2
        };
        let started = tokio::time::Instant::now();
        let h264_header = tokio::sync::Notify::new();
        let record = async {
            let (mut frame, timing) = framing::read_frame_observed(&mut stream, |meta| {
                if meta["codec"] == "h264" {
                    h264_header.notify_one();
                }
                received_meta = Some(meta.clone())
            })
            .await?;
            let mut extra = [0];
            ensure!(
                AsyncReadExt::read(&mut stream, &mut extra).await? == 0,
                "trailing media stream bytes"
            );
            frame.meta["transport"]["client_first_byte_ns"] = json!(timing.first_byte_ns);
            frame.meta["transport"]["client_complete_ns"] = json!(transport::monotonic_ns());
            frame.meta["transport"]["client_clock_domain"] = json!(transport::clock_domain());
            Ok::<_, anyhow::Error>(frame)
        };
        tokio::pin!(record);
        let deadline = tokio::time::sleep(duration);
        tokio::pin!(deadline);
        let mut h264 = ordered_h264;
        loop {
            tokio::select! {
                result = &mut record => break result,
                // Latest-only CLI measurement still receives H264 records, but
                // never allocates an unconsumed decoder FIFO. Its recognized
                // H264 AU gets the same completion deadline as video mode.
                _ = h264_header.notified(), if !h264 => {
                    h264 = true;
                    deadline.as_mut().reset(started + Duration::from_secs(10));
                }
                _ = &mut deadline => anyhow::bail!("media receive deadline"),
            }
        }
    };
    match read.await {
        Ok(frame) => Some(frame),
        Err(error) => {
            let _ = stream.get_mut().stop(1u32.into());
            let reason = format!("{error:#}");
            println!(
                "{}",
                json!({"event":"client_media_discarded","client_ns":transport::monotonic_ns(),
                "clock_domain":transport::clock_domain(),"reason":reason,
                "seq":received_meta.as_ref().map(|m| &m["seq"]),
                "codec_sequence":received_meta.as_ref().map(|m| &m["codec_sequence"]),
                "is_keyframe":received_meta.as_ref().map(|m| &m["is_keyframe"])})
            );
            let source = if let Some(queue) = video_queue {
                // Apply loss at this AU's position before accepting the next
                // stream. A delayed UI notification must not invalidate a
                // later queued or in-progress recovery IDR a second time.
                queue.invalidate(&reason);
                LOCAL_APPLIED_MEDIA_LOSS_SOURCE
            } else {
                "client_receive"
            };
            losses.report(source, &reason, received_meta.as_ref());
            None
        }
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
