use crate::{commands::Request, frame_queue::FrameRoutes};
use anyhow::{Context, Result};
use anyremote_session::{
    ControlRequest, Identity, InputRequest, ServerEvent, read_message, write_message,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet};

/// Lock-free media/transport counters sampled only on freeze/error snapshots.
pub(crate) struct NetTelemetry {
    started: Instant,
    video_rx: AtomicU64,
    audio_rx: AtomicU64,
    last_video_rx_ms: AtomicU64,
    last_audio_rx_ms: AtomicU64,
    media_errors: AtomicU64,
    quic_stats: Mutex<Option<Arc<dyn Fn() -> String + Send + Sync>>>,
}

impl NetTelemetry {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            video_rx: AtomicU64::new(0),
            audio_rx: AtomicU64::new(0),
            last_video_rx_ms: AtomicU64::new(u64::MAX),
            last_audio_rx_ms: AtomicU64::new(u64::MAX),
            media_errors: AtomicU64::new(0),
            quic_stats: Mutex::new(None),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn bind_connection(&self, stats: Arc<dyn Fn() -> String + Send + Sync>) {
        self.video_rx.store(0, Ordering::Relaxed);
        self.audio_rx.store(0, Ordering::Relaxed);
        self.last_video_rx_ms.store(u64::MAX, Ordering::Relaxed);
        self.last_audio_rx_ms.store(u64::MAX, Ordering::Relaxed);
        self.media_errors.store(0, Ordering::Relaxed);
        *self.quic_stats.lock().unwrap_or_else(|e| e.into_inner()) = Some(stats);
    }

    pub fn on_video(&self) {
        self.video_rx.fetch_add(1, Ordering::Relaxed);
        self.last_video_rx_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    pub fn on_audio(&self) {
        self.audio_rx.fetch_add(1, Ordering::Relaxed);
        self.last_audio_rx_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    pub fn on_media_error(&self) {
        self.media_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn summary(&self) -> String {
        let now = self.now_ms();
        let idle = |last: u64| -> String {
            if last == u64::MAX {
                "none".to_owned()
            } else {
                format!("{}ms", now.saturating_sub(last))
            }
        };
        let quic = self
            .quic_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or_else(|| "none".to_owned(), |f| f());
        format!(
            "net(vrx={} v_idle={} arx={} a_idle={} merr={}) quic({quic})",
            self.video_rx.load(Ordering::Relaxed),
            idle(self.last_video_rx_ms.load(Ordering::Relaxed)),
            self.audio_rx.load(Ordering::Relaxed),
            idle(self.last_audio_rx_ms.load(Ordering::Relaxed)),
            self.media_errors.load(Ordering::Relaxed),
        )
    }
}

pub enum Outgoing {
    Microphone(crate::microphone::Uplink),
    Exchange {
        id: u64,
        connection_id: u64,
        attachment: u64,
        action: crate::EmbeddedExchange,
        scope: anyremote_windows_exchange::Scope,
    },
    Connect(u64),
    Disconnect(u64),
    Control(ControlRequest),
    Input(InputRequest),
    Quit,
}

pub enum Incoming {
    FocusPresented {
        id: u64,
        session_id: Option<u64>,
        connection_id: u64,
        target: crate::attachment_switch::SelectionTarget,
        attachment: u64,
        generation: u64,
        focus: crate::embedded::FocusAction,
    },
    DesktopAction {
        id: u64,
        connection_id: u64,
        action: crate::DesktopAction,
    },
    Microphone {
        id: u64,
        connection_id: u64,
        attachment: u64,
        enabled: bool,
    },
    ConfigureSessionAudio {
        allowed: bool,
    },
    ConfigureSessionMicrophone {
        allowed: bool,
        device_id: Option<String>,
    },
    View {
        id: u64,
        connection_id: u64,
        action: crate::core::ViewAction,
        background_restore: bool,
    },
    HintWindowPlacement {
        window_id: u64,
        placement: crate::embedded::MappedWindowPlacement,
    },
    SetDesktopWindowSuspend {
        active: bool,
    },
    SweepDesktopSuspended,
    DropDesktopSuspendedWindow {
        window_id: u64,
    },
    HintPopupAnchor {
        window_id: u64,
        anchor: crate::embedded::PopupAnchor,
    },
    HintLocalTrayAnchor {
        local: [i32; 2],
    },
    ConfigureAutoMapIgnoredApps {
        apps: Vec<String>,
    },
    ApplyWindowPlacements {
        connection_id: u64,
        placements: Vec<(u64, crate::embedded::MappedWindowPlacement)>,
    },
    Exchange {
        id: u64,
        connection_id: u64,
        attachment: u64,
        action: crate::EmbeddedExchange,
    },
    CancelExchange {
        id: u64,
        connection_id: u64,
        attachment: u64,
    },
    ExchangeFinished {
        id: u64,
        connection_id: u64,
        attachment: u64,
        result: Result<(), String>,
    },
    CatalogRead {
        id: u64,
        connection_id: u64,
        command: anyremote_session::Command,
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
    DragFeedback(anyremote_session::drag_feedback::Packet),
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
            .map_err(|_| anyhow::anyhow!("viewer event queue closed"))?;
        (self.wake)();
        Ok(())
    }

    pub fn try_send(&self, event: Incoming) -> bool {
        if self.sender.try_send(event).is_ok() {
            (self.wake)();
            true
        } else {
            false
        }
    }

    pub fn blocking_send(&self, event: Incoming) -> Result<()> {
        self.sender
            .blocking_send(event)
            .map_err(|_| anyhow::anyhow!("viewer event queue closed"))?;
        (self.wake)();
        Ok(())
    }
}

pub fn start(
    address: SocketAddr,
    identity_path: PathBuf,
    events: Events,
    frames: FrameRoutes,
    audio: crate::playback::Receiver,
) -> Result<(
    mpsc::Sender<Outgoing>,
    std::thread::JoinHandle<()>,
    Arc<NetTelemetry>,
)> {
    // Parse once on startup. Do not log this file's contents or private key.
    let identity = Identity::load(&identity_path)?;
    let telemetry = Arc::new(NetTelemetry::new());
    let worker_telemetry = Arc::clone(&telemetry);
    // Bounded above ClientCore's 256 in-flight request ceiling so a burst of
    // input/control effects never trips try_send(Full) on the viewer thread.
    let (sender, mut receiver) = mpsc::channel(512);
    let thread = std::thread::Builder::new()
        .name("debug-client-network".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let clipboard=anyremote_windows_exchange::Exchange::default();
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
                                    result = connected(link, &mut receiver, &events, &frames, &clipboard, &audio, &worker_telemetry) => result,
                                };
                                frames.retain(|_| false);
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
                            Outgoing::Control(_) | Outgoing::Input(_) | Outgoing::Exchange{..} | Outgoing::Microphone(_) => {}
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
    Ok((sender, thread, telemetry))
}

async fn connected(
    mut link: anyremote_session::Link,
    commands: &mut mpsc::Receiver<Outgoing>,
    events: &Events,
    frames: &FrameRoutes,
    clipboard: &anyremote_windows_exchange::Exchange,
    audio: &crate::playback::Receiver,
    telemetry: &Arc<NetTelemetry>,
) -> Result<(bool, u64)> {
    let connection = link.connection.clone();
    let stats_connection = connection.clone();
    telemetry.bind_connection(Arc::new(move || {
        anyremote_session::format_connection_stats(&stats_connection)
    }));
    let remote_address = connection.remote_address();
    let peer_fingerprint = link.peer_id.clone();
    let mut media = link.media_receiver();
    let microphone_sender = link.audio_sender();
    let connection_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let received_epoch = Arc::clone(&connection_epoch);
    let passkey_grant: Arc<std::sync::Mutex<Option<crate::passkey::NativeGrant>>> =
        Arc::new(std::sync::Mutex::new(None));
    let uac_authorized = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let clipboard_sync: Arc<
        std::sync::Mutex<Option<anyremote_windows_exchange::ClipboardSyncSession>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let control_passkey_grant = Arc::clone(&passkey_grant);
    let stream_passkey_grant = Arc::clone(&passkey_grant);
    let control_uac_authorized = Arc::clone(&uac_authorized);
    let stream_uac_authorized = Arc::clone(&uac_authorized);
    let control_clipboard_sync = Arc::clone(&clipboard_sync);
    let stream_clipboard_sync = Arc::clone(&clipboard_sync);
    let transfer_compression = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control_transfer_compression = Arc::clone(&transfer_compression);
    let control_sync_connection = connection.clone();
    let next_passkey_op = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let mut readers = JoinSet::<Result<()>>::new();
    let control_events = events.clone();
    readers.spawn(async move {
        let mut session_allowed = true;
        let mut default_desktop = true;
        loop {
            let event = read_message::<_, ServerEvent>(&mut link.control.recv).await?;
            event.validate()?;
            match &event {
                ServerEvent::Welcome {
                    session_id,
                    connection_id,
                    clipboard_sync: sync_supported,
                    transfer_compression: compression_supported,
                    ..
                } => {
                    received_epoch.store(*connection_id, std::sync::atomic::Ordering::Release);
                    control_uac_authorized.store(true, std::sync::atomic::Ordering::Release);
                    control_transfer_compression
                        .store(*compression_supported, std::sync::atomic::Ordering::Release);
                    session_allowed = true;
                    default_desktop = true;
                    let grant = crate::passkey::NativeGrant::new(
                        *session_id,
                        *connection_id,
                        1,
                        remote_address,
                        peer_fingerprint.clone(),
                        anyremote_windows_passkey::Policy::interactive_https(true),
                    )
                    .ok();
                    *control_passkey_grant
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = grant;
                    if *sync_supported {
                        anyremote_windows_exchange::set_diagnostic_sink(Arc::new(|msg| {
                            crate::log_diagnostic(msg);
                        }));
                        match anyremote_windows_exchange::ClipboardSyncSession::start_client(
                            control_sync_connection.clone(),
                            true,
                        ) {
                            Ok(session) => {
                                *control_clipboard_sync
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = Some(session);
                            }
                            Err(error) => {
                                crate::log_diagnostic(&format!(
                                    "clipboard_sync client start failed: {error:#}"
                                ));
                            }
                        }
                    }
                }
                ServerEvent::WindowsSessionChanged { status }
                | ServerEvent::WindowsSessionStatus { status, .. } => {
                    let allowed =
                        status.state == anyremote_session::WindowsSessionState::RemoteAllowed;
                    session_allowed = allowed;
                    control_uac_authorized.store(allowed, std::sync::atomic::Ordering::Release);
                    if let Some(sync) = control_clipboard_sync
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        sync.set_allowed(session_allowed && default_desktop);
                    }
                    if !allowed {
                        control_passkey_grant
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take();
                    }
                }
                ServerEvent::InputDesktopChanged { state, .. } => {
                    default_desktop = *state == anyremote_session::InputDesktopState::DefaultActive;
                    if let Some(sync) = control_clipboard_sync
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        sync.set_allowed(session_allowed && default_desktop);
                    }
                }
                _ => {}
            }
            control_events
                .send(Incoming::Server(Box::new(event)))
                .await?;
        }
    });
    let server_stream_connection = connection.clone();
    let persistent_video_frames = frames.clone();
    let persistent_video_events = events.clone();
    let persistent_video_telemetry = Arc::clone(telemetry);
    let passkey_acceptor = tokio::spawn(async move {
        let mut channels = JoinSet::new();
        let mut sync_channels = JoinSet::new();
        let mut video_channels = JoinSet::new();
        let mut uac_active = false;
        let (uac_done_tx, mut uac_done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        loop {
            tokio::select! {
                Some(_) = channels.join_next(), if !channels.is_empty() => {}
                Some(_) = sync_channels.join_next(), if !sync_channels.is_empty() => {}
                Some(_) = video_channels.join_next(), if !video_channels.is_empty() => {}
                Some(()) = uac_done_rx.recv() => {
                    uac_active = false;
                }
                accepted = anyremote_session::uac::ServerStream::accept(&server_stream_connection) => {
                    match accepted {
                        Ok(anyremote_session::uac::ServerStream::Passkey(stream)) => {
                            if channels.len() < anyremote_session::passkey::MAX_CONCURRENT_CHANNELS {
                                let grant = Arc::clone(&stream_passkey_grant);
                                let next_op = Arc::clone(&next_passkey_op);
                                channels.spawn(async move {
                                    let _ = handle_passkey_stream(stream, grant, next_op).await;
                                });
                            }
                        }
                        Ok(anyremote_session::uac::ServerStream::Uac(stream)) => {
                            if !uac_active {
                                uac_active = true;
                                let auth = Arc::clone(&stream_uac_authorized);
                                let done = uac_done_tx.clone();
                                channels.spawn(async move {
                                    let _ = crate::uac_view::handle_uac_stream(stream, auth).await;
                                    let _ = done.send(());
                                });
                            }
                        }
                        Ok(anyremote_session::uac::ServerStream::ClipboardSync(stream)) => {
                            let sync = stream_clipboard_sync
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(sync) = sync && sync_channels.len() < 16 {
                                sync_channels.spawn(async move {
                                    if let Err(error) = sync.handle_incoming_stream(stream).await {
                                        crate::log_diagnostic(&format!(
                                            "clipboard_sync client incoming stream ended: {error:#}"
                                        ));
                                    }
                                });
                            }
                        }
                        Ok(anyremote_session::uac::ServerStream::Video(mut stream)) => {
                            if video_channels.len() < anyremote_session::MAX_MAPPED_WINDOWS * 2 {
                                let frames = persistent_video_frames.clone();
                                let events = persistent_video_events.clone();
                                let telemetry = Arc::clone(&persistent_video_telemetry);
                                let conn = server_stream_connection.clone();
                                video_channels.spawn(async move {
                                    loop {
                                        match stream.recv_frame(Duration::from_secs(10)).await {
                                            Ok(Some(frame)) => {
                                                let mapping_id = frame.header.mapping_id;
                                                telemetry.on_video();
                                                if frames.push(frame) {
                                                    (events.wake)();
                                                }
                                                if let Err(error) = stream.ack_frame(mapping_id).await {
                                                    if conn.close_reason().is_none() {
                                                        telemetry.on_media_error();
                                                        let _ = events.try_send(Incoming::MediaError(
                                                            format!("persistent video ack: {error:#}"),
                                                        ));
                                                    }
                                                    break;
                                                }
                                            }
                                            Ok(None) => break,
                                            Err(error) => {
                                                if conn.close_reason().is_none() {
                                                    telemetry.on_media_error();
                                                    let _ = events.try_send(Incoming::MediaError(
                                                        format!("{error:#}"),
                                                    ));
                                                }
                                                break;
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        Err(_) => {
                            if server_stream_connection.close_reason().is_some() {
                                break;
                            }
                        }
                    }
                }
            }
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
    // Dedicated audio datagram reader isolated from uni-stream video and
    // viewer `DragFeedback` channel backpressure.
    let datagram_conn = connection.clone();
    let datagram_audio = audio.clone();
    let datagram_telemetry = Arc::clone(telemetry);
    let datagram_events = events.clone();
    readers.spawn(async move {
        loop {
            match datagram_conn.read_datagram().await {
                Ok(bytes) => match anyremote_session::audio::decode_opus_datagram_batch(&bytes) {
                    Ok(batch) => {
                        for frame in batch {
                            datagram_telemetry.on_audio();
                            datagram_audio.packet(frame);
                        }
                    }
                    Err(error) => {
                        datagram_telemetry.on_media_error();
                        let _ = datagram_events
                            .try_send(Incoming::MediaError(format!("audio datagram: {error:#}")));
                    }
                },
                Err(error) => {
                    if let Some(reason) = datagram_conn.close_reason() {
                        anyhow::bail!("{reason}");
                    }
                    // If datagrams are disabled/unsupported on this peer, park cleanly
                    // while uni-stream audio continues on the media stream task.
                    let _ = error;
                    std::future::pending::<()>().await;
                }
            }
        }
    });
    let media_events = events.clone();
    let media_frames = frames.clone();
    let media_audio = audio.clone();
    let media_telemetry = Arc::clone(telemetry);
    readers.spawn(async move {
        loop {
            match media.recv_stream_packet().await {
                Ok(anyremote_session::MediaPacket::DragFeedback(packet)) => {
                    media_events.send(Incoming::DragFeedback(packet)).await?
                }
                Ok(anyremote_session::MediaPacket::Audio(frame)) => {
                    media_telemetry.on_audio();
                    media_audio.packet(frame);
                }
                Ok(anyremote_session::MediaPacket::Video(frame)) => {
                    media_telemetry.on_video();
                    if media_frames.push(frame) {
                        (media_events.wake)();
                    }
                }
                Err(error) => {
                    media_telemetry.on_media_error();
                    // A malformed stream may not identify a window. Each decoder
                    // recovers its own prediction chain on the next discontinuity.
                    // Never back-pressure the QUIC media reader on diagnostic notices.
                    let _ = media_events.try_send(Incoming::MediaError(format!("{error:#}")));
                    // A closed QUIC connection is terminal; a rejected uni stream is recoverable.
                    if let Some(reason) = connection.close_reason() {
                        anyhow::bail!("{reason}");
                    }
                }
            }
        }
    });
    let mut exchanges = JoinSet::new();
    let mut microphones = JoinSet::new();
    let outcome = loop {
        tokio::select! {
            Some(_) = microphones.join_next(), if !microphones.is_empty() => {}
            Some(done) = exchanges.join_next(), if !exchanges.is_empty() => events.send(done?).await?,
            result = readers.join_next() => {
                if let Some(reason) = link.connection.close_reason() {
                    break Err(anyhow::anyhow!("{reason}"));
                }
                break Err(anyhow::anyhow!("connection reader stopped: {result:?}"));
            }
            command = commands.recv() => match command {
                Some(Outgoing::Microphone(uplink)) => {
                    if uplink.connection_id == connection_epoch.load(std::sync::atomic::Ordering::Acquire) {
                        microphones.spawn(uplink.send(microphone_sender.clone()));
                    }
                }
                Some(Outgoing::Exchange{id,connection_id,attachment,action,scope}) => {
                    if exchanges.is_empty() {
                        let conn=link.connection.clone();
                        let native=clipboard.clone();
                        let compress = transfer_compression.load(std::sync::atomic::Ordering::Acquire);
                        exchanges.spawn(async move {
                            let result=anyremote_windows_exchange::client_with_compression(conn,native,scope,attachment,id,action,compress).await.map_err(|e|e.to_string());
                            Incoming::ExchangeFinished{id,connection_id,attachment,result}
                        });
                    } else {
                        events.send(Incoming::ExchangeFinished{id,connection_id,attachment,result:Err("previous clipboard exchange still finishing".into())}).await?;
                    }
                }
                Some(Outgoing::Control(request)) => {
                    if let Err(error) = tokio::time::timeout(Duration::from_secs(15), write_message(&mut link.control.send, &request)).await.context("control write deadline").and_then(|r|r) { break Err(error); }
                }
                Some(Outgoing::Input(request)) => {
                    if let Err(error) = tokio::time::timeout(Duration::from_secs(15), write_message(&mut link.input.send, &request)).await.context("input write deadline").and_then(|r|r) { break Err(error); }
                }
                Some(Outgoing::Disconnect(id)) => break Ok((false,id)),
                Some(Outgoing::Connect(id)) => {
                    events.send(Incoming::Connected { id, peer: link.peer_id.clone() }).await?;
                }
                Some(Outgoing::Quit) | None => break Ok((true,0)),
            }
        }
    };
    clipboard_sync
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    passkey_grant
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    passkey_acceptor.abort();
    let _ = passkey_acceptor.await;
    audio.clear();
    microphones.shutdown().await;
    let close_reason = match &outcome {
        Ok((true, _)) => "debug client quit".to_owned(),
        Ok((false, _)) => "debug client disconnected".to_owned(),
        Err(error) => {
            let mut reason = format!("debug client error: {error:#}");
            while reason.len() > 160 {
                reason.pop();
            }
            reason
        }
    };
    link.connection.close(0_u32.into(), close_reason.as_bytes());
    readers.abort_all();
    while readers.join_next().await.is_some() {}
    outcome
}

async fn handle_passkey_stream(
    mut stream: anyremote_session::passkey::Stream,
    grant_slot: Arc<std::sync::Mutex<Option<crate::passkey::NativeGrant>>>,
    next_op: Arc<std::sync::atomic::AtomicU64>,
) -> Result<()> {
    use anyremote_windows_passkey::{
        Reject, Request, cancel_response, credential_response, diagnostic_command,
        failure_response, local_capability,
    };

    while let Some(packet) = stream.read_packet().await? {
        let parsed = match Request::parse_detailed(&packet) {
            Ok(req) => req,
            Err((reject, reason)) => {
                crate::log_diagnostic(&format!(
                    "passkey parse rejected bytes={} cmd={:?} reject={reject:?} reason={reason}",
                    packet.len(),
                    diagnostic_command(&packet),
                ));
                stream.write_packet(&failure_response(reject)).await?;
                continue;
            }
        };

        let reply = match parsed {
            Request::ApiVersion | Request::PlatformAvailable => {
                let has_grant = grant_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if !has_grant {
                    failure_response(Reject::Denied)
                } else {
                    local_capability(&parsed).unwrap_or_else(failure_response)
                }
            }
            Request::Cancel { cancellation } => {
                let has_grant = {
                    let guard = grant_slot.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(grant) = guard.as_ref() {
                        grant.cancel_by_remote_id(cancellation);
                        true
                    } else {
                        false
                    }
                };
                if has_grant {
                    cancel_response()
                } else {
                    failure_response(Reject::Denied)
                }
            }
            Request::Authenticate(prepared) => {
                let kind = prepared.summary().kind;
                let pending = {
                    let mut guard = grant_slot.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(grant) = guard.as_mut() {
                        let (session_id, connection_id, grant_id) = grant.session_binding();
                        let binding = crate::passkey::Binding {
                            session_id,
                            connection_id,
                            grant_id,
                            operation_id: next_op
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                            request_sha256: prepared.summary().request_sha256,
                        };
                        grant.begin(binding, *prepared)
                    } else {
                        Err(Reject::Denied)
                    }
                };

                match pending {
                    Err(reject) => {
                        crate::log_diagnostic(&format!(
                            "passkey begin rejected kind={kind:?} bytes={} reject={reject:?}",
                            packet.len(),
                        ));
                        failure_response(reject)
                    }
                    Ok(pending) => {
                        let mut unexpected = [0u8; 1];
                        let outcome = tokio::select! {
                            biased;
                            outcome = pending.result() => Some(outcome),
                            _ = stream.recv.read(&mut unexpected) => None,
                        };
                        let Some(outcome) = outcome else {
                            return Ok(());
                        };
                        match outcome {
                            Ok(cred) => credential_response(&cred).unwrap_or_else(|reject| {
                                crate::log_diagnostic(&format!(
                                    "passkey response encode rejected kind={kind:?} reject={reject:?}"
                                ));
                                failure_response(reject)
                            }),
                            Err(reject) => failure_response(reject),
                        }
                    }
                }
            }
        };

        stream.write_packet(&reply).await?;
    }

    let _ = stream.finish();
    Ok(())
}
