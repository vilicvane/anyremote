use crate::{
    framing::{self, Frame},
    identity::Identity,
    transport,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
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
        tokio::spawn(async move {
            let _guard = guard;
            let mut tasks = JoinSet::<Result<()>>::new();
            tasks.spawn(async move {
                while let Some(request) = request_rx.recv().await {
                    framing::validate_request(&request)?;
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
                    let value = framing::read_json(&mut reader).await?;
                    reader_events
                        .send(value)
                        .await
                        .context("client event receiver closed")?;
                    reader_wake();
                }
            });
            let media_wake = wake.clone();
            tasks.spawn(async move {
                loop {
                    let mut stream = media_connection.accept_uni().await?;
                    let frame = tokio::time::timeout(Duration::from_secs(10), async {
                        let frame = framing::read_frame(&mut stream).await?;
                        let mut extra = [0];
                        ensure!(
                            AsyncReadExt::read(&mut stream, &mut extra).await? == 0,
                            "trailing JPEG stream bytes"
                        );
                        Ok::<_, anyhow::Error>(frame)
                    })
                    .await;
                    match frame {
                        Ok(Ok(frame)) => {
                            media_count.fetch_add(1, Ordering::Relaxed);
                            frame_tx.send_replace(Some(Arc::new(frame)));
                            media_wake();
                        }
                        // Each JPEG is independent. A reset/timeout drops only this image.
                        Ok(Err(_)) | Err(_) if media_connection.close_reason().is_none() => {
                            let _ = stream.stop(1u32.into());
                        }
                        Ok(Err(error)) => return Err(error),
                        Err(error) => return Err(error.into()),
                    }
                }
            });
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
