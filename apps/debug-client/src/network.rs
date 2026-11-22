use crate::{commands::Request, frame_queue::FrameQueue};
use anyhow::{Context, Result};
use anyremote_session::{
    ControlRequest, Identity, InputRequest, ServerEvent, read_message, write_message,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};

pub enum Outgoing {
    Connect(u64),
    Disconnect(u64),
    Control(ControlRequest),
    Input(InputRequest),
    Quit,
}

pub enum Incoming {
    View { id: u64, connection_id: u64, action: crate::core::ViewAction },
    ReadAsset {
        id: u64,
        connection_id: u64,
        window_id: u64,
        kind: anyremote_session::WindowAssetKind,
    },
    Select {
        id: u64,
        connection_id: u64,
        intent: crate::EmbeddedIntent,
    },
    Command(Request),
    CommandError(String),
    Connected {
        id: u64,
        peer: String,
    },
    Disconnected {
        id: u64,
        reason: String,
    },
    Server(Box<ServerEvent>),
    MediaError(String),
    EndOfInput,
}

#[derive(Clone)]
pub struct Events {
    pub sender: mpsc::Sender<Incoming>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

impl Events {
    pub async fn send(&self, event: Incoming) -> Result<()> {
        self.sender
            .send(event)
            .await
            .context("viewer event queue closed")?;
        (self.wake)();
        Ok(())
    }

    pub fn blocking_send(&self, event: Incoming) -> Result<()> {
        self.sender
            .blocking_send(event)
            .context("viewer event queue closed")?;
        (self.wake)();
        Ok(())
    }
}

pub fn start(
    address: SocketAddr,
    identity_path: PathBuf,
    events: Events,
    frames: Arc<Mutex<FrameQueue>>,
) -> Result<(mpsc::Sender<Outgoing>, std::thread::JoinHandle<()>)> {
    // Parse once on startup. Do not log this file's contents or private key.
    let identity = Identity::load(&identity_path)?;
    let (sender, mut receiver) = mpsc::channel(128);
    let thread = std::thread::Builder::new()
        .name("debug-client-network".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    while let Some(command) = receiver.recv().await {
                        match command {
                            Outgoing::Connect(id) => {
                                let connection = tokio::select! {
                                    _ = events.sender.closed() => break,
                                    result = tokio::time::timeout(
                                        Duration::from_secs(10),
                                        anyremote_session::connect(address, &identity),
                                    ) => result,
                                };
                                let link = match connection {
                                    Ok(Ok(link)) => link,
                                    Ok(Err(error)) => {
                                        events
                                            .send(Incoming::Disconnected {
                                                id,
                                                reason: format!("connection failed: {error:#}"),
                                            })
                                            .await?;
                                        continue;
                                    }
                                    Err(error) => {
                                        events
                                            .send(Incoming::Disconnected {
                                                id,
                                                reason: format!("connection deadline: {error}"),
                                            })
                                            .await?;
                                        continue;
                                    }
                                };
                                events
                                    .send(Incoming::Connected {
                                        id,
                                        peer: link.peer_id.clone(),
                                    })
                                    .await?;
                                let result = tokio::select! {
                                    _ = events.sender.closed() => break,
                                    result = connected(link, &mut receiver, &events, &frames) => result,
                                };
                                frames.lock().expect("frame queue poisoned").clear();
                                match result {
                                    Ok((true, _)) => break,
                                    Ok((false, id)) => {
                                        events
                                            .send(Incoming::Disconnected {
                                                id,
                                                reason: "requested".into(),
                                            })
                                            .await?
                                    }
                                    Err(error) => {
                                        events
                                            .send(Incoming::Disconnected {
                                                id: 0,
                                                reason: format!("{error:#}"),
                                            })
                                            .await?
                                    }
                                }
                            }
                            Outgoing::Quit => break,
                            Outgoing::Disconnect(id) => {
                                events
                                    .send(Incoming::Disconnected {
                                        id,
                                        reason: "already disconnected".into(),
                                    })
                                    .await?
                            }
                            Outgoing::Control(_) | Outgoing::Input(_) => {}
                        }
                    }
                    Ok(())
                })
            })();
            if let Err(error) = result {
                let _ = events.blocking_send(Incoming::Disconnected {
                    id: 0,
                    reason: format!("network worker: {error:#}"),
                });
            }
        })?;
    Ok((sender, thread))
}

async fn connected(
    mut link: anyremote_session::Link,
    commands: &mut mpsc::Receiver<Outgoing>,
    events: &Events,
    frames: &Arc<Mutex<FrameQueue>>,
) -> Result<(bool, u64)> {
    let connection = link.connection.clone();
    let mut media = link.media_receiver();
    let mut readers = JoinSet::<Result<()>>::new();
    let control_events = events.clone();
    readers.spawn(async move {
        loop {
            let event = read_message::<_, ServerEvent>(&mut link.control.recv).await?;
            event.validate()?;
            control_events
                .send(Incoming::Server(Box::new(event)))
                .await?;
        }
    });
    let input_events = events.clone();
    readers.spawn(async move {
        loop {
            let event = read_message::<_, ServerEvent>(&mut link.input.recv).await?;
            event.validate()?;
            input_events.send(Incoming::Server(Box::new(event))).await?;
        }
    });
    let media_events = events.clone();
    let media_frames = frames.clone();
    readers.spawn(async move {
        loop {
            match media.recv().await {
                Ok(frame) => {
                    media_frames
                        .lock()
                        .expect("frame queue poisoned")
                        .push(frame);
                    (media_events.wake)();
                }
                Err(error) => {
                    media_frames.lock().expect("frame queue poisoned").recover();
                    media_events
                        .send(Incoming::MediaError(format!("{error:#}")))
                        .await?;
                    // A closed QUIC connection is terminal; a rejected uni stream is recoverable.
                    if let Some(reason) = connection.close_reason() {
                        anyhow::bail!("{reason}");
                    }
                }
            }
        }
    });
    let outcome = loop {
        tokio::select! {
            result = readers.join_next() => {
                break Err(anyhow::anyhow!("connection reader stopped: {result:?}"));
            }
            command = commands.recv() => match command {
                Some(Outgoing::Control(request)) => {
                    if let Err(error) = tokio::time::timeout(Duration::from_secs(5), write_message(&mut link.control.send, &request)).await.context("control write deadline").and_then(|r|r) { break Err(error); }
                }
                Some(Outgoing::Input(request)) => {
                    if let Err(error) = tokio::time::timeout(Duration::from_secs(5), write_message(&mut link.input.send, &request)).await.context("input write deadline").and_then(|r|r) { break Err(error); }
                }
                Some(Outgoing::Disconnect(id)) => break Ok((false,id)),
                Some(Outgoing::Connect(id)) => {
                    events.send(Incoming::Connected { id, peer: link.peer_id.clone() }).await?;
                }
                Some(Outgoing::Quit) | None => break Ok((true,0)),
            }
        }
    };
    link.connection
        .close(0_u32.into(), b"debug client disconnected");
    readers.abort_all();
    while readers.join_next().await.is_some() {}
    outcome
}
