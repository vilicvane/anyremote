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
    io::{AsyncReadExt, BufReader},
    sync::{mpsc, watch},
    task::JoinSet,
};

pub type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Client {
    pub events: mpsc::Receiver<Value>,
    pub frames: watch::Receiver<Option<Arc<Frame>>>,
    requests: mpsc::Sender<Value>,
    connection: quinn::Connection,
    received_frames: Arc<AtomicU64>,
    _endpoint: quinn::Endpoint,
}

impl Client {
    pub async fn connect(address: SocketAddr, identity: &Identity, wake: Wake) -> Result<Self> {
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
) -> Result<()> {
    let mut readers = JoinSet::<Result<Option<Frame>>>::new();
    let mut published_sequence = 0;
    loop {
        tokio::select! {
            incoming = connection.accept_uni(), if readers.len() < transport::MEDIA_IN_FLIGHT => {
                let mut stream = incoming?;
                let losses = losses.clone();
                readers.spawn(async move {
                    let mut received_meta = None;
                    let result = tokio::time::timeout(transport::MEDIA_DEADLINE * 2, async {
                        let (mut frame, timing) = framing::read_frame_observed(&mut stream, |meta| received_meta = Some(meta.clone())).await?;
                        let mut extra = [0];
                        ensure!(AsyncReadExt::read(&mut stream, &mut extra).await? == 0, "trailing media stream bytes");
                        frame.meta["transport"]["client_first_byte_ns"] = json!(timing.first_byte_ns);
                        frame.meta["transport"]["client_complete_ns"] = json!(transport::monotonic_ns());
                        frame.meta["transport"]["client_clock_domain"] = json!(transport::clock_domain());
                        Ok::<_, anyhow::Error>(frame)
                    }).await;
                    match result {
                        Ok(Ok(frame)) => Ok(Some(frame)),
                        error => {
                            let _ = stream.stop(1u32.into());
                            let reason = format!("{error:?}");
                            println!("{}", json!({"event":"client_media_discarded","client_ns":transport::monotonic_ns(),"clock_domain":transport::clock_domain(),"reason":reason}));
                            losses.report("client_receive", &reason, received_meta.as_ref());
                            Ok(None)
                        }
                    }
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
