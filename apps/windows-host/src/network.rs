use crate::{
    runtime::{Bridge, Message},
    server_state::{
        DISCONNECT_CLIENTS_SIGNAL, DirectoryWatch, HostStatusTracker, STOP_HOST_SIGNAL,
    },
};
use anyhow::{Context, Result};
use anyremote_session::{ControlRequest, InputRequest, Link, Server, read_message, write_message};
use anyremote_windows_video::Cancellation;
use std::{
    collections::{HashMap, VecDeque},
    io::BufRead,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

pub(crate) mod outbox;

/// Must accommodate a full focused-attachment pipeline burst plus concurrent
/// background views so `Routes::take()` is not stalled onto `slot.pending`.
const VIDEO_DELIVERY_CHANNEL_CAPACITY: usize =
    crate::media_delivery::ACTIVE_MAX_IN_FLIGHT as usize + anyremote_session::MAX_MAPPED_WINDOWS;

const _: () = assert!(
    VIDEO_DELIVERY_CHANNEL_CAPACITY > crate::media_delivery::ACTIVE_MAX_IN_FLIGHT as usize
);

/// Lock-free per-connection transport/media counters sampled only on freeze or
/// recovery diagnostics.
pub(crate) struct HostNetTelemetry {
    started: Instant,
    video_started: AtomicU64,
    video_acked: AtomicU64,
    video_failed: AtomicU64,
    video_in_flight: AtomicU64,
    last_video_tx_ms: AtomicU64,
    audio_sent: AtomicU64,
    audio_dropped: AtomicU64,
    audio_in_flight: AtomicU64,
    rate_scale_pct: AtomicU64,
    last_min_rtt_ms: AtomicU64,
    last_qdelay_ms: AtomicU64,
    rate_backoffs: AtomicU64,
    quic_stats: Arc<dyn Fn() -> String + Send + Sync>,
}

impl HostNetTelemetry {
    pub(crate) fn new(connection: anyremote_session::passkey::Connection) -> Self {
        Self {
            started: Instant::now(),
            video_started: AtomicU64::new(0),
            video_acked: AtomicU64::new(0),
            video_failed: AtomicU64::new(0),
            video_in_flight: AtomicU64::new(0),
            last_video_tx_ms: AtomicU64::new(u64::MAX),
            audio_sent: AtomicU64::new(0),
            audio_dropped: AtomicU64::new(0),
            audio_in_flight: AtomicU64::new(0),
            rate_scale_pct: AtomicU64::new(100),
            last_min_rtt_ms: AtomicU64::new(0),
            last_qdelay_ms: AtomicU64::new(0),
            rate_backoffs: AtomicU64::new(0),
            quic_stats: Arc::new(move || anyremote_session::format_connection_stats(&connection)),
        }
    }

    fn on_rate_sample(&self, scale_pct: u8, min_rtt_ms: u64, qdelay_ms: u64, backed_off: bool) {
        self.rate_scale_pct
            .store(u64::from(scale_pct), Ordering::Relaxed);
        self.last_min_rtt_ms.store(min_rtt_ms, Ordering::Relaxed);
        self.last_qdelay_ms.store(qdelay_ms, Ordering::Relaxed);
        if backed_off {
            self.rate_backoffs.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn on_video_start(&self) {
        self.video_started.fetch_add(1, Ordering::Relaxed);
        self.video_in_flight.fetch_add(1, Ordering::Relaxed);
        self.last_video_tx_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    fn on_video_finish(&self, delivered: bool) {
        let _ = self
            .video_in_flight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
        if delivered {
            self.video_acked.fetch_add(1, Ordering::Relaxed);
        } else {
            self.video_failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn on_video_start_failed(&self) {
        self.video_failed.fetch_add(1, Ordering::Relaxed);
    }

    fn on_audio_start(&self) {
        self.audio_sent.fetch_add(1, Ordering::Relaxed);
        self.audio_in_flight.fetch_add(1, Ordering::Relaxed);
    }

    fn on_audio_datagram(&self) {
        self.audio_sent.fetch_add(1, Ordering::Relaxed);
    }

    fn on_audio_finish(&self) {
        let _ = self
            .audio_in_flight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    fn on_audio_drop(&self) {
        self.audio_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn ms_since_video_tx(&self) -> Option<u64> {
        let last = self.last_video_tx_ms.load(Ordering::Relaxed);
        (last != u64::MAX).then(|| self.now_ms().saturating_sub(last))
    }

    pub(crate) fn summary(&self) -> String {
        let v_idle = self
            .ms_since_video_tx()
            .map_or_else(|| "none".to_owned(), |ms| format!("{ms}ms"));
        format!(
            "net(v_st={} v_ack={} v_fail={} v_if={} v_idle={} a_tx={} a_drop={} a_if={}) rate(scale={} min_rtt={}ms qd={}ms bo={}) quic({})",
            self.video_started.load(Ordering::Relaxed),
            self.video_acked.load(Ordering::Relaxed),
            self.video_failed.load(Ordering::Relaxed),
            self.video_in_flight.load(Ordering::Relaxed),
            v_idle,
            self.audio_sent.load(Ordering::Relaxed),
            self.audio_dropped.load(Ordering::Relaxed),
            self.audio_in_flight.load(Ordering::Relaxed),
            self.rate_scale_pct.load(Ordering::Relaxed),
            self.last_min_rtt_ms.load(Ordering::Relaxed),
            self.last_qdelay_ms.load(Ordering::Relaxed),
            self.rate_backoffs.load(Ordering::Relaxed),
            (self.quic_stats)(),
        )
    }
}

pub(crate) async fn serve(
    server: Server,
    bridge: Bridge,
    state_directory: Option<PathBuf>,
) -> Result<()> {
    let local_listen = server.local_addr()?.to_string();
    let status_tracker = state_directory
        .as_ref()
        .map(|dir| HostStatusTracker::new(dir.clone(), local_listen.clone()))
        .transpose()?;
    let mut dir_watch = state_directory
        .as_deref()
        .map(DirectoryWatch::start)
        .transpose()?;
    let live_connections: Arc<
        std::sync::Mutex<std::collections::HashMap<u64, anyremote_session::passkey::Connection>>,
    > = Arc::default();
    let _passkey_listener = bridge
        .webauthn_pipe
        .as_ref()
        .map(|endpoint| {
            crate::passkey_bridge::Listener::start(
                endpoint.clone(),
                bridge.clone(),
                Arc::clone(&live_connections),
                tokio::runtime::Handle::current(),
            )
        })
        .transpose()?;
    let _uac_task = tokio::spawn(crate::uac_bridge::run_host_bridge(
        bridge.uac_target.clone(),
        Arc::clone(&live_connections),
    ));
    bridge.send(Message::Listening).await?;
    println!(
        "{}",
        serde_json::json!({"event":"ready","pid":std::process::id(),"listen":local_listen,"session_id":bridge.session_id,"windows":bridge.targets})
    );
    let (quit_tx, quit_rx) = oneshot::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(line) if line.trim() == "quit" => {
                    let _ = quit_tx.send(());
                    break;
                }
                Err(_) => break,
                _ => {}
            }
        }
    });
    let quit = async {
        if quit_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(quit);
    let mut clients = JoinSet::new();
    let mut session_power_guard: Option<crate::power::ActiveSessionPowerGuard> = None;
    // Accept includes TLS and channel negotiation. Keep that future alive when an
    // unrelated client finishes; dropping it would close the pending connection.
    let mut accepting = Box::pin(server.accept());
    loop {
        if !clients.is_empty() && session_power_guard.is_none() {
            match crate::power::ActiveSessionPowerGuard::acquire("AnyRemote active client session")
            {
                Ok(guard) => session_power_guard = Some(guard),
                Err(error) => {
                    crate::diagnostic!("active session power request unavailable: {error:#}");
                }
            }
        } else if clients.is_empty() && session_power_guard.is_some() {
            session_power_guard = None;
        }
        tokio::select! {
            _=bridge.stopped()=>break,
            _=tokio::signal::ctrl_c()=>break,
            _=&mut quit=>break,
            changed = async {
                match &mut dir_watch {
                    Some(watch) => watch.receiver.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if changed && let Some(tracker) = &status_tracker {
                    if tracker.take_signal(STOP_HOST_SIGNAL) {
                        break;
                    }
                    if tracker.take_signal(DISCONNECT_CLIENTS_SIGNAL) {
                        tracker.disconnect_all(b"disconnected by local operator");
                    }
                    tracker.disconnect_revoked(server.trust());
                }
            },
            accepted=&mut accepting=>{
                match accepted {
                    Ok(link)=>{
                        if clients.len()>=16 {link.connection.close(1_u32.into(),b"host connection limit");}
                        else {clients.spawn(client(link,bridge.clone(),status_tracker.clone(),Arc::clone(&live_connections)));}
                    }
                    Err(error)=>crate::diagnostic!("{}",serde_json::json!({"event":"accept_error","error":error.to_string()})),
                }
                accepting=Box::pin(server.accept());
            },
            ended=clients.join_next(),if !clients.is_empty()=>if let Some(result)=ended {
                match result {Ok(Ok(()))=>{},Ok(Err(error))=>crate::diagnostic!("client ended: {error:#}"),Err(error)=>crate::diagnostic!("client task failed: {error}")}
            },
        }
    }
    drop(session_power_guard);
    let close_reason = shutdown_close_reason(&bridge);
    let open_connections: Vec<_> = live_connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for conn in &open_connections {
        conn.close(0_u32.into(), close_reason);
    }
    if !open_connections.is_empty() {
        // Brief pause so QUIC flushes CONNECTION_CLOSE frames with the
        // terminal reason before aborting client tasks and closing the socket.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    if let Some(tracker) = &status_tracker {
        tracker.clear_on_exit();
    }
    Ok(())
}

fn shutdown_close_reason(bridge: &Bridge) -> &'static [u8] {
    *bridge
        .shutdown_reason
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

async fn client(
    link: Link,
    bridge: Bridge,
    status_tracker: Option<Arc<HostStatusTracker>>,
    live_connections: Arc<
        std::sync::Mutex<std::collections::HashMap<u64, anyremote_session::passkey::Connection>>,
    >,
) -> Result<()> {
    let connection = link.connection.clone();
    let remote_address = connection.remote_address().to_string();
    let paired_client = link.paired_client;
    let audio_sender = link.audio_sender();
    let (microphone, mut microphone_route) =
        tokio::sync::watch::channel::<Option<crate::microphone::Route>>(None);
    let (audio, audio_receiver) = mpsc::channel(48);
    let mut media_sender = link.media_sender();
    let peer = link.peer_id.clone();
    let peer_for_status = peer.clone();
    let cancellation = Cancellation::new()?;
    let (events, control_output, input_output) = outbox::channel();
    let mut feedback = events.feedback();
    let feedback_sender = media_sender.clone();
    let (media, mut media_receiver) =
        mpsc::channel::<crate::runtime::VideoTx>(VIDEO_DELIVERY_CHANNEL_CAPACITY);
    let persistent_video = Arc::new(AtomicBool::new(false));
    let telemetry = Arc::new(HostNetTelemetry::new(connection.clone()));
    let (reply, response) = oneshot::channel();
    bridge
        .send(Message::Connect {
            peer,
            events,
            media,
            persistent_video: Arc::clone(&persistent_video),
            audio,
            microphone,
            cancellation: cancellation.clone(),
            telemetry: Some(Arc::clone(&telemetry)),
            result: reply,
        })
        .await?;
    let id = response
        .await
        .context("host rejected session registration")?;
    live_connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, connection.clone());
    if let Some(tracker) = &status_tracker {
        let closer_conn = connection.clone();
        tracker.client_connected(
            id,
            peer_for_status,
            paired_client,
            remote_address,
            Arc::new(move |code, reason| {
                closer_conn.close(code.into(), reason);
            }),
        );
    }
    struct DisconnectStatusGuard {
        id: u64,
        tracker: Option<Arc<HostStatusTracker>>,
        connections: Arc<
            std::sync::Mutex<
                std::collections::HashMap<u64, anyremote_session::passkey::Connection>,
            >,
        >,
    }
    impl Drop for DisconnectStatusGuard {
        fn drop(&mut self) {
            self.connections
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
            if let Some(tracker) = &self.tracker {
                tracker.client_disconnected(self.id);
            }
        }
    }
    let _status_guard = DisconnectStatusGuard {
        id,
        tracker: status_tracker,
        connections: live_connections,
    };
    let clipboard_sync = if bridge.clipboard_sync_enabled {
        match anyremote_windows_exchange::ClipboardSyncSession::start_host(
            connection.clone(),
            *bridge.clipboard_sync_allowed.borrow(),
            "--clipboard-sync-worker",
        ) {
            Ok(session) => Some(session),
            Err(error) => {
                crate::diagnostic!("clipboard sync unavailable on host: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let mut clipboard_sync_rx = bridge.clipboard_sync_allowed.clone();
    let clipboard_sync_for_auth = clipboard_sync.clone();
    let clipboard_sync_auth_watcher = async move {
        let Some(sync) = clipboard_sync_for_auth else {
            return std::future::pending::<Result<()>>().await;
        };
        while clipboard_sync_rx.changed().await.is_ok() {
            sync.set_allowed(*clipboard_sync_rx.borrow_and_update());
        }
        Ok::<(), anyhow::Error>(())
    };
    let control_send = link.control.send;
    let mut control_receive = link.control.recv;
    let input_send = link.input.send;
    let mut input_receive = link.input.recv;
    let control_reader = async {
        loop {
            let request: ControlRequest = read_message(&mut control_receive).await?;
            bridge
                .send(Message::Control {
                    connection: id,
                    request,
                })
                .await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let input_reader = async {
        loop {
            let request: InputRequest = read_message(&mut input_receive).await?;
            bridge
                .send(Message::Input {
                    connection: id,
                    request,
                })
                .await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let control_writer = write_events(control_send, control_output, "control reply deadline");
    let input_writer = write_events(input_send, input_output, "input reply deadline");
    let feedback_writer = async {
        while feedback.changed().await.is_ok() {
            let packet = feedback.borrow_and_update().clone();
            if let Some(packet) = packet
                && let Err(error) = feedback_sender
                    .send_feedback(&packet, Instant::now() + Duration::from_secs(2))
                    .await
            {
                crate::diagnostic!("drag feedback stream: {error:#}");
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let video_telemetry = Arc::clone(&telemetry);
    let video_conn = connection.clone();
    let video_persistent = Arc::clone(&persistent_video);
    let video_writer = async {
        // Pipeline video frames over either negotiated persistent ARV2
        // bidirectional per-attachment streams (strict FIFO, zero per-frame
        // stream churn, 8-byte reverse mapping_id ACKs) or legacy ARV1
        // per-frame unidirectional streams.
        let mut in_flight: JoinSet<(u64, Result<()>)> = JoinSet::new();
        let mut persistent_streams: HashMap<u64, mpsc::Sender<PersistentVideoCmd>> = HashMap::new();
        let mut persistent_tasks: JoinSet<()> = JoinSet::new();
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<PersistentAck>();
        let mut persistent_in_flight: usize = 0;
        let mut rate = AdaptiveRateController::new(Instant::now());
        let mut closed = false;
        let sample_rate = async |rate: &mut AdaptiveRateController,
                                 conn: &anyremote_session::passkey::Connection,
                                 telemetry: &HostNetTelemetry,
                                 bridge: &Bridge,
                                 id: u64| {
            let stats = conn.stats();
            let prev = rate.scale_pct;
            let changed = rate.sample(
                Instant::now(),
                stats.path.rtt.as_millis() as u64,
                stats.path.cwnd,
                stats.path.sent_packets,
                stats.path.lost_packets,
                stats.path.congestion_events,
            );
            telemetry.on_rate_sample(
                rate.scale_pct,
                rate.min_rtt_ms.unwrap_or(0),
                rate.last_qdelay_ms,
                changed.is_some_and(|next| next < prev),
            );
            if let Some(scale_pct) = changed {
                let _ = bridge
                    .send(Message::BitrateScale {
                        connection: id,
                        scale_pct,
                    })
                    .await;
            }
        };
        loop {
            let total_in_flight = in_flight.len() + persistent_in_flight;
            tokio::select! {
                biased;
                Some(_) = persistent_tasks.join_next(), if !persistent_tasks.is_empty() => {}
                Some(ack) = ack_rx.recv() => {
                    match ack {
                        PersistentAck::Retired => {
                            persistent_in_flight = persistent_in_flight.saturating_sub(1);
                            video_telemetry.on_video_finish(true);
                        }
                        PersistentAck::Delivered(attachment) => {
                            persistent_in_flight = persistent_in_flight.saturating_sub(1);
                            video_telemetry.on_video_finish(true);
                            sample_rate(&mut rate, &video_conn, &video_telemetry, &bridge, id).await;
                            bridge
                                .send(Message::MediaSent {
                                    connection: id,
                                    attachment,
                                    delivered: true,
                                })
                                .await?;
                        }
                        PersistentAck::Failed(attachment, error) => {
                            persistent_in_flight = persistent_in_flight.saturating_sub(1);
                            video_telemetry.on_video_finish(false);
                            if let Some(scale_pct) = rate.on_delivery_failure(Instant::now()) {
                                video_telemetry.on_rate_sample(
                                    scale_pct,
                                    rate.min_rtt_ms.unwrap_or(0),
                                    rate.last_qdelay_ms,
                                    true,
                                );
                                let _ = bridge
                                    .send(Message::BitrateScale {
                                        connection: id,
                                        scale_pct,
                                    })
                                    .await;
                            }
                            bridge
                                .send(Message::MediaSent {
                                    connection: id,
                                    attachment,
                                    delivered: false,
                                })
                                .await?;
                            crate::diagnostic!("media frame discarded; IDR requested: {error:#}");
                        }
                    }
                    if closed && in_flight.is_empty() && persistent_in_flight == 0 {
                        break;
                    }
                }
                Some(done) = in_flight.join_next(), if !in_flight.is_empty() => {
                    let (attachment, result) = done.context("video ack task panicked")?;
                    video_telemetry.on_video_finish(result.is_ok());
                    if result.is_err()
                        && let Some(scale_pct) = rate.on_delivery_failure(Instant::now())
                    {
                        video_telemetry.on_rate_sample(
                            scale_pct,
                            rate.min_rtt_ms.unwrap_or(0),
                            rate.last_qdelay_ms,
                            true,
                        );
                        let _ = bridge
                            .send(Message::BitrateScale {
                                connection: id,
                                scale_pct,
                            })
                            .await;
                    } else {
                        sample_rate(&mut rate, &video_conn, &video_telemetry, &bridge, id).await;
                    }
                    bridge
                        .send(Message::MediaSent {
                            connection: id,
                            attachment,
                            delivered: result.is_ok(),
                        })
                        .await?;
                    if let Err(error) = result {
                        crate::diagnostic!("media frame discarded; IDR requested: {error:#}");
                    }
                    if closed && in_flight.is_empty() && persistent_in_flight == 0 {
                        break;
                    }
                }
                // Only armed while a video frame is actively in flight so a
                // stalled transfer backs off bitrate within 250 ms instead of
                // waiting for the full 2 s transmission deadline; zero idle timer.
                _ = tokio::time::sleep(AdaptiveRateController::SAMPLE_INTERVAL), if total_in_flight > 0 => {
                    sample_rate(&mut rate, &video_conn, &video_telemetry, &bridge, id).await;
                }
                maybe_tx = media_receiver.recv(), if !closed && in_flight.len() < media_sender.video_capacity() => {
                    let Some(tx) = maybe_tx else {
                        closed = true;
                        for (_, sender) in persistent_streams.drain() {
                            let _ = sender.try_send(PersistentVideoCmd::Retire);
                        }
                        if in_flight.is_empty() && persistent_in_flight == 0 {
                            break;
                        }
                        continue;
                    };
                    let delivery = match tx {
                        crate::runtime::VideoTx::Retire(attachment) => {
                            if let Some(sender) = persistent_streams.remove(&attachment) {
                                let _ = sender.try_send(PersistentVideoCmd::Retire);
                            }
                            continue;
                        }
                        crate::runtime::VideoTx::Frame(delivery) => *delivery,
                    };
                    if rate.is_sample_due(Instant::now()) {
                        // Sample periodically while frames arrive and across
                        // idle gaps without running a standing idle timer.
                        sample_rate(&mut rate, &video_conn, &video_telemetry, &bridge, id).await;
                    }
                    let attachment = delivery.frame.header.attachment;
                    let deadline = Instant::now() + Duration::from_secs(2);
                    if video_persistent.load(Ordering::Acquire) {
                        let sender = persistent_streams
                            .entry(attachment)
                            .or_insert_with(|| {
                                let (cmd_tx, cmd_rx) = mpsc::channel(
                                    anyremote_session::media::MAX_ACTIVE_VIDEO_IN_FLIGHT as usize
                                        + 4,
                                );
                                persistent_tasks.spawn(run_persistent_video_stream(
                                    attachment,
                                    video_conn.clone(),
                                    cmd_rx,
                                    ack_tx.clone(),
                                ));
                                cmd_tx
                            })
                            .clone();
                        match sender.try_send(PersistentVideoCmd::Frame {
                            frame: Box::new(delivery.frame),
                            high_priority: delivery.high_priority,
                            deadline,
                        }) {
                            Ok(()) => {
                                video_telemetry.on_video_start();
                                persistent_in_flight += 1;
                            }
                            Err(_) => {
                                persistent_streams.remove(&attachment);
                                video_telemetry.on_video_start_failed();
                                bridge
                                    .send(Message::MediaSent {
                                        connection: id,
                                        attachment,
                                        delivered: false,
                                    })
                                    .await?;
                                crate::diagnostic!(
                                    "persistent media stream queue full/closed; IDR requested"
                                );
                            }
                        }
                        continue;
                    }
                    match media_sender
                        .start_video_owned(
                            delivery.frame,
                            delivery.high_priority,
                            deadline,
                        )
                        .await
                    {
                        Ok(transfer) => {
                            video_telemetry.on_video_start();
                            in_flight.spawn(async move { (attachment, transfer.await) });
                        }
                        Err(error) => {
                            video_telemetry.on_video_start_failed();
                            if let Some(scale_pct) = rate.on_delivery_failure(Instant::now()) {
                                video_telemetry.on_rate_sample(
                                    scale_pct,
                                    rate.min_rtt_ms.unwrap_or(0),
                                    rate.last_qdelay_ms,
                                    true,
                                );
                                let _ = bridge
                                    .send(Message::BitrateScale {
                                        connection: id,
                                        scale_pct,
                                    })
                                    .await;
                            }
                            bridge
                                .send(Message::MediaSent {
                                    connection: id,
                                    attachment,
                                    delivered: false,
                                })
                                .await?;
                            crate::diagnostic!("media frame discarded; IDR requested: {error:#}");
                        }
                    }
                }
                else => break,
            }
        }
        drop(persistent_streams);
        persistent_tasks.abort_all();
        while persistent_tasks.join_next().await.is_some() {}
        Ok::<(), anyhow::Error>(())
    };
    let clipboard_sync_for_streams = clipboard_sync.clone();
    let exchanges =
        async {
            use anyremote_session::{clipboard_sync::ClientStream, exchange::Status};
            let mut sync_tasks = JoinSet::new();
            loop {
                let accepted = tokio::select! {
                    Some(_) = sync_tasks.join_next(), if !sync_tasks.is_empty() => continue,
                    accepted = ClientStream::accept(&connection) => accepted?,
                };
                let mut stream = match accepted {
                    ClientStream::Exchange(stream) => stream,
                    ClientStream::ClipboardSync(sync_stream) => {
                        if let Some(sync) = clipboard_sync_for_streams.clone()
                            && sync_tasks.len() < 16
                        {
                            sync_tasks.spawn(async move {
                                if let Err(error) = sync.handle_incoming_stream(sync_stream).await {
                                    crate::diagnostic!("clipboard sync stream ended: {error:#}");
                                }
                            });
                        }
                        continue;
                    }
                };
                let request =
                    match tokio::time::timeout(Duration::from_secs(5), stream.read_request_body())
                        .await
                    {
                        Ok(Ok(request)) => request,
                        Ok(Err(error)) => {
                            crate::diagnostic!("clipboard exchange request failed: {error:#}");
                            continue;
                        }
                        Err(_) => {
                            crate::diagnostic!("clipboard exchange request timed out");
                            continue;
                        }
                    };
                let (reply, result) = oneshot::channel();
                bridge
                    .send(Message::BeginExchange {
                        connection: id,
                        request,
                        reply,
                    })
                    .await?;
                let Some(permit) = result.await? else {
                    if write_message(&mut stream.send, &Status::Refused)
                        .await
                        .is_ok()
                        && stream.send.finish().is_ok()
                    {
                        stream.complete();
                    }
                    continue;
                };
                let verify = async || -> Result<()> {
                    let (reply, result) = oneshot::channel();
                    bridge
                        .send(Message::CheckExchange {
                            connection: id,
                            request,
                            reply,
                        })
                        .await?;
                    anyhow::ensure!(
                        result.await?,
                        "attachment no longer permits clipboard exchange"
                    );
                    Ok(())
                };
                let on_files_published = async |paths: Vec<PathBuf>| {
                    if request.drop_client_point.is_none() {
                        return;
                    }
                    let (reply, resolved) = oneshot::channel();
                    if bridge
                        .send(Message::ResolveDropTarget {
                            connection: id,
                            request,
                            reply,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let Ok(Some((hwnd_raw, screen_point))) = resolved.await else {
                        return;
                    };
                    let delivery = tokio::time::timeout(
                        Duration::from_secs(5),
                        tokio::task::spawn_blocking(move || {
                            crate::direct_drop::deliver_to_shell_window(
                                windows::Win32::Foundation::HWND(hwnd_raw as *mut _),
                                screen_point,
                                &paths,
                            )
                        }),
                    )
                    .await;
                    if let Ok(Ok(Err(error))) = delivery {
                        crate::diagnostic!("direct file drop fallback to clipboard: {error:#}");
                    }
                };
                if let Err(error) = anyremote_windows_exchange::server_with_drop(
                    stream,
                    request.direction,
                    permit.native,
                    permit.scope,
                    verify,
                    on_files_published,
                )
                .await
                {
                    crate::diagnostic!("clipboard exchange failed: {error:#}");
                }
                bridge
                    .send(Message::EndExchange {
                        connection: id,
                        request,
                    })
                    .await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
    let microphone_reader = async {
        loop {
            let mut stream = connection.accept_uni().await?;
            let route = microphone_route.borrow_and_update().clone();
            if let Some(route) = route {
                // The client may only send ARA1 PCM to the current local grant.
                // Bound the read and cancel it immediately on selection or device loss.
                let packet = tokio::select! {
                    biased;
                    changed = microphone_route.changed() => {
                        changed.context("microphone authority ended")?;
                        None
                    }
                    packet = tokio::time::timeout(crate::audio::PACKET_AGE, async {
                        let frame = anyremote_session::audio::read_frame(&mut stream).await?;
                        anyhow::ensure!(stream.read(&mut [0;1]).await?.is_none(), "trailing microphone bytes");
                        Ok::<_,anyhow::Error>(frame)
                    }) => packet.ok().and_then(Result::ok),
                };
                if let Some(packet) = packet
                    && route.push(packet).is_ok()
                {
                    continue;
                }
            }
            let _ = stream.stop(1u32.into());
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let audio_telemetry = Arc::clone(&telemetry);
    let outcome = tokio::select! {
        result=microphone_reader=>result,
        result=send_audio(audio_sender, audio_receiver, audio_telemetry)=>result,
        result=exchanges=>result,
        result=clipboard_sync_auth_watcher=>result,
        result=control_reader=>result,
        result=input_reader=>result,
        result=control_writer=>result,
        result=input_writer=>result,
        result=video_writer=>result,
        result=feedback_writer=>result,
        reason=connection.closed()=>{
            crate::diagnostic!("client connection={id} closed: {reason}");
            Ok(())
        },
    };
    drop(clipboard_sync);
    let _ = cancellation.cancel();
    connection.close(0_u32.into(), shutdown_close_reason(&bridge));
    bridge.send(Message::Disconnect { connection: id }).await?;
    outcome
}

enum PersistentVideoCmd {
    Frame {
        frame: Box<anyremote_session::media::VideoFrame>,
        high_priority: bool,
        deadline: Instant,
    },
    Retire,
}

enum PersistentAck {
    Delivered(u64),
    Failed(u64, anyhow::Error),
    Retired,
}

async fn run_persistent_video_stream(
    attachment: u64,
    conn: anyremote_session::passkey::Connection,
    mut rx: mpsc::Receiver<PersistentVideoCmd>,
    ack_tx: mpsc::UnboundedSender<PersistentAck>,
) {
    let mut stream: Option<(
        anyremote_session::VideoStreamWriter,
        anyremote_session::VideoStreamAckReader,
    )> = None;
    let mut pending: VecDeque<(u64, Instant)> = VecDeque::new();

    loop {
        let next_deadline = pending.front().map(|(_, dl)| *dl);
        tokio::select! {
            biased;
            ack_res = async {
                match stream.as_mut() {
                    Some((_, acks)) => acks.recv_ack().await,
                    None => std::future::pending().await,
                }
            } => {
                match ack_res {
                    Ok(Some(mapping_id)) => {
                        match pending.pop_front() {
                            Some((expected, _)) if expected == mapping_id => {
                                let _ = ack_tx.send(PersistentAck::Delivered(attachment));
                            }
                            Some((expected, _)) => {
                                stream.take();
                                let _ = ack_tx.send(PersistentAck::Failed(
                                    attachment,
                                    anyhow::anyhow!(
                                        "persistent video ACK mismatch: expected {expected}, got {mapping_id}"
                                    ),
                                ));
                                while pending.pop_front().is_some() {
                                    let _ = ack_tx.send(PersistentAck::Failed(
                                        attachment,
                                        anyhow::anyhow!("persistent video stream reset"),
                                    ));
                                }
                            }
                            None => {
                                stream.take();
                            }
                        }
                    }
                    Ok(None) => {
                        stream.take();
                        while pending.pop_front().is_some() {
                            let _ = ack_tx.send(PersistentAck::Failed(
                                attachment,
                                anyhow::anyhow!("receiver closed persistent video stream"),
                            ));
                        }
                    }
                    Err(err) => {
                        stream.take();
                        let msg = format!("{err:#}");
                        while pending.pop_front().is_some() {
                            let _ = ack_tx.send(PersistentAck::Failed(
                                attachment,
                                anyhow::anyhow!("persistent video ack error: {msg}"),
                            ));
                        }
                    }
                }
            }
            _ = async {
                match next_deadline {
                    Some(dl) => tokio::time::sleep_until(dl.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                stream.take();
                while pending.pop_front().is_some() {
                    let _ = ack_tx.send(PersistentAck::Failed(
                        attachment,
                        anyhow::anyhow!("media transmission deadline expired"),
                    ));
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    None | Some(PersistentVideoCmd::Retire) => {
                        if let Some((writer, acks)) = stream.take()
                            && pending.is_empty()
                        {
                            writer.finish();
                            acks.finish();
                        }
                        while pending.pop_front().is_some() {
                            let _ = ack_tx.send(PersistentAck::Retired);
                        }
                        return;
                    }
                    Some(PersistentVideoCmd::Frame {
                        frame,
                        high_priority,
                        deadline,
                    }) => {
                        let mapping_id = frame.header.mapping_id;
                        let is_keyframe = frame.header.keyframe;
                        if is_keyframe
                            && let Some((_, oldest_dl)) = pending.front()
                            && oldest_dl.saturating_duration_since(Instant::now())
                                < Duration::from_millis(1_800)
                        {
                            stream.take();
                            while pending.pop_front().is_some() {
                                let _ = ack_tx.send(PersistentAck::Failed(
                                    attachment,
                                    anyhow::anyhow!("stalled video epoch superseded by keyframe"),
                                ));
                            }
                        }
                        if stream.is_none() {
                            match anyremote_session::VideoStreamSender::open(
                                &conn,
                                high_priority,
                                deadline,
                            )
                            .await
                            {
                                Ok(opened) => stream = Some(opened.split()),
                                Err(err) => {
                                    let _ = ack_tx.send(PersistentAck::Failed(attachment, err));
                                    continue;
                                }
                            }
                        }
                        let write_deadline = pending
                            .front()
                            .map_or(deadline, |(_, oldest)| deadline.min(*oldest));
                        let (writer, _) = stream.as_mut().expect("opened above");
                        writer.set_priority(high_priority);
                        match writer.write_frame(*frame, write_deadline).await {
                            Ok(()) => {
                                pending.push_back((mapping_id, deadline));
                            }
                            Err(err) => {
                                let msg = format!("{err:#}");
                                stream.take();
                                let _ = ack_tx.send(PersistentAck::Failed(attachment, err));
                                while pending.pop_front().is_some() {
                                    let _ = ack_tx.send(PersistentAck::Failed(
                                        attachment,
                                        anyhow::anyhow!("persistent video write failed: {msg}"),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn write_events<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut events: mpsc::Receiver<outbox::Delivery>,
    deadline_context: &'static str,
) -> Result<()> {
    while let Some(delivery) = events.recv().await {
        tokio::time::timeout(
            Duration::from_secs(15),
            write_message(&mut writer, &delivery.event),
        )
        .await
        .context(deadline_context)??;
        drop(delivery);
    }
    Ok(())
}

async fn send_audio(
    mut sender: anyremote_session::AudioSender,
    mut receiver: mpsc::Receiver<crate::audio::Delivery>,
    telemetry: Arc<HostNetTelemetry>,
) -> Result<()> {
    let mut writes = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            done = writes.join_next(), if !writes.is_empty() => {
                telemetry.on_audio_finish();
                done.context("audio writer ended")?.context("audio writer panicked")?;
            }
            delivery = receiver.recv(), if writes.len() < anyremote_session::AudioSender::CAPACITY => {
                let Some(mut delivery) = delivery else { return Ok(()) };
                if Instant::now() >= delivery.expires || !*delivery.allowed.borrow_and_update() {
                    telemetry.on_audio_drop();
                    continue;
                }
                match sender.try_send_datagram(&delivery.frame) {
                    Ok(true) => {
                        telemetry.on_audio_datagram();
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        telemetry.on_audio_drop();
                        continue;
                    }
                }
                let started = tokio::select! {
                    biased;
                    _ = delivery.allowed.changed() => continue,
                    result = sender.start_app(&delivery.frame, delivery.expires) => result,
                };
                let Ok(acknowledgement) = started else {
                    telemetry.on_audio_drop();
                    continue;
                };
                telemetry.on_audio_start();
                writes.spawn(async move {
                    // Cancellation drops the writer, resetting this packet's
                    // stream. Sequence gaps are visible at the receiver.
                    tokio::select! {
                        biased;
                        _ = delivery.allowed.changed() => {}
                        _ = acknowledgement => {}
                    }
                });
            }
        }
    }
}

/// Lightweight AIMD bitrate scaler driven by QUIC path telemetry (`rtt`,
/// `cwnd`, queueing delay over drift-protected `min_rtt`, packet loss ratio,
/// congestion events, and delivery deadline expirations). Keeps scrolling and
/// focus switches responsive over Wi-Fi / Tailscale instead of driving into
/// bufferbloat or sawtooth bitrate oscillation.
struct AdaptiveRateController {
    scale_pct: u8,
    last_sample: Instant,
    last_change: Instant,
    recovery_holdoff_until: Option<Instant>,
    min_rtt_ms: Option<u64>,
    min_rtt_updated: Instant,
    last_qdelay_ms: u64,
    high_delay_streak: u8,
    prev_sent: u64,
    prev_lost: u64,
    prev_cong: u64,
    initialized: bool,
}

impl AdaptiveRateController {
    const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
    const INCREASE_COOLDOWN: Duration = Duration::from_millis(1_500);
    const RECOVERY_HOLDOFF: Duration = Duration::from_secs(3);
    const MIN_RTT_WINDOW: Duration = Duration::from_secs(60);
    const HIGH_RTT_MS: u64 = 150;
    const QUEUE_DELAY_MS: u64 = 80;
    const CLEAN_RTT_MS: u64 = 100;
    const CLEAN_QDELAY_MS: u64 = 50;
    const DELAY_STREAK_LIMIT: u8 = 2;
    const MIN_CONGESTION_EVENTS: u64 = 1;

    fn new(now: Instant) -> Self {
        Self {
            scale_pct: 100,
            last_sample: now,
            last_change: now,
            recovery_holdoff_until: None,
            min_rtt_ms: None,
            min_rtt_updated: now,
            last_qdelay_ms: 0,
            high_delay_streak: 0,
            prev_sent: 0,
            prev_lost: 0,
            prev_cong: 0,
            initialized: false,
        }
    }

    fn is_sample_due(&self, now: Instant) -> bool {
        !self.initialized || now.saturating_duration_since(self.last_sample) >= Self::SAMPLE_INTERVAL
    }

    fn cwnd_backoff_cap_pct(cwnd_bytes: u64, rtt_ms: u64) -> u8 {
        if cwnd_bytes == 0 {
            return 100;
        }
        // Target 75% of cwnd-implied delivery rate (`cwnd * 8_000 / rtt_ms`)
        // relative to the high-DPI active max mean bitrate so congestion snaps
        // encoder output below bottleneck pacing in a single step.
        let rtt = rtt_ms.max(5);
        let target_bps = cwnd_bytes.saturating_mul(6_000) / rtt;
        let reference = u64::from(crate::encoder_worker::ACTIVE_MAX_MEAN_BITRATE);
        let pct = target_bps.saturating_mul(100) / reference;
        pct.clamp(u64::from(crate::encoder_worker::MIN_RATE_SCALE_PCT), 100) as u8
    }

    fn on_delivery_failure(&mut self, now: Instant) -> Option<u8> {
        let next = ((u32::from(self.scale_pct) * 3) / 4)
            .max(u32::from(crate::encoder_worker::MIN_RATE_SCALE_PCT)) as u8;
        self.last_sample = now;
        self.high_delay_streak = 0;
        self.recovery_holdoff_until = Some(now + Self::RECOVERY_HOLDOFF);
        if next != self.scale_pct {
            self.scale_pct = next;
            self.last_change = now;
            Some(next)
        } else {
            None
        }
    }

    fn sample(
        &mut self,
        now: Instant,
        rtt_ms: u64,
        cwnd_bytes: u64,
        sent_packets: u64,
        lost_packets: u64,
        congestion_events: u64,
    ) -> Option<u8> {
        if !self.initialized {
            self.initialized = true;
            self.last_sample = now;
            self.last_change = now;
            self.min_rtt_ms = Some(rtt_ms);
            self.min_rtt_updated = now;
            self.last_qdelay_ms = 0;
            self.prev_sent = sent_packets;
            self.prev_lost = lost_packets;
            self.prev_cong = congestion_events;
            return None;
        }
        if now.saturating_duration_since(self.last_sample) < Self::SAMPLE_INTERVAL {
            return None;
        }
        let delta_sent = sent_packets.saturating_sub(self.prev_sent);
        let delta_lost = lost_packets.saturating_sub(self.prev_lost);
        let delta_cong = congestion_events.saturating_sub(self.prev_cong);
        self.last_sample = now;
        self.prev_sent = sent_packets;
        self.prev_lost = lost_packets;
        self.prev_cong = congestion_events;

        // Always track lower RTT immediately, but only refresh `min_rtt` upward
        // after MIN_RTT_WINDOW on a genuinely clean sample so sustained
        // congestion never poisons the baseline and masks queueing delay.
        let clean_for_baseline =
            delta_lost == 0 && delta_cong == 0 && rtt_ms <= Self::CLEAN_RTT_MS;
        let min_rtt = match self.min_rtt_ms {
            Some(prev) if rtt_ms < prev => {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
            Some(_)
                if now.saturating_duration_since(self.min_rtt_updated) >= Self::MIN_RTT_WINDOW
                    && clean_for_baseline =>
            {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
            Some(prev) => prev,
            None => {
                self.min_rtt_ms = Some(rtt_ms);
                self.min_rtt_updated = now;
                rtt_ms
            }
        };
        let queue_delay_ms = rtt_ms.saturating_sub(min_rtt);
        self.last_qdelay_ms = queue_delay_ms;

        if queue_delay_ms >= Self::QUEUE_DELAY_MS {
            self.high_delay_streak = self.high_delay_streak.saturating_add(1);
        } else {
            self.high_delay_streak = 0;
        }

        // Ignore transient single-sample Wi-Fi / Tailscale RTT jitter, but
        // back off immediately on any CUBIC congestion event, meaningful loss,
        // sustained queueing, or severe absolute RTT inflation.
        let high_loss = delta_sent >= 20 && delta_lost.saturating_mul(100) >= delta_sent * 3;
        let congested = delta_cong >= Self::MIN_CONGESTION_EVENTS
            || high_loss
            || rtt_ms >= Self::HIGH_RTT_MS
            || self.high_delay_streak >= Self::DELAY_STREAK_LIMIT;
        let holdoff_elapsed = self.recovery_holdoff_until.is_none_or(|until| now >= until);
        let next = if congested {
            self.high_delay_streak = 0;
            let stepped = ((u32::from(self.scale_pct) * 3) / 4)
                .max(u32::from(crate::encoder_worker::MIN_RATE_SCALE_PCT))
                as u8;
            stepped.min(Self::cwnd_backoff_cap_pct(cwnd_bytes, rtt_ms))
        } else if delta_lost == 0
            && delta_cong == 0
            && rtt_ms <= Self::CLEAN_RTT_MS
            && queue_delay_ms < Self::CLEAN_QDELAY_MS
            && holdoff_elapsed
            && now.saturating_duration_since(self.last_change) >= Self::INCREASE_COOLDOWN
        {
            self.scale_pct.saturating_add(5).min(100)
        } else {
            self.scale_pct
        };
        if next != self.scale_pct {
            self.scale_pct = next;
            self.last_change = now;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn adaptive_rate_controller_handles_jitter_cwnd_backoff_holdoff_and_slow_recovery() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        let ample_cwnd = 512 * 1024;
        assert_eq!(rate.sample(t0, 10, ample_cwnd, 100, 0, 0), None);

        // Single-sample Tailscale/Wi-Fi jitter (+55 ms) with zero loss/congestion
        // must NOT reduce bitrate on a healthy link.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(250), 65, ample_cwnd, 200, 0, 0),
            None
        );
        // One high-delay sample (+85 ms) arms the streak without premature backoff.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(500), 95, ample_cwnd, 300, 0, 0),
            None
        );
        // Sustained queueing delay (2nd consecutive >= 80 ms) backs off -25% (100 -> 75).
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(750), 95, ample_cwnd, 400, 0, 0),
            Some(75)
        );
        // First CUBIC congestion event reacts immediately and respects a shrunken
        // cwnd pacing cap (80 KB @ 35 ms -> 75% * 18.3 Mbps / 28 Mbps = 48%).
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(1_000), 35, 80_000, 500, 2, 1),
            Some(48)
        );
        // Delivery failure cuts -25% (48 -> 36) and arms a 3 s recovery holdoff.
        let t_fail = t0 + Duration::from_millis(1_050);
        assert_eq!(rate.on_delivery_failure(t_fail), Some(36));

        // Clean samples during the 3 s holdoff must NOT ramp back up prematurely.
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(2), 20, ample_cwnd, 700, 2, 1),
            None
        );
        // Once holdoff + 1.5 s cooldown elapse on a clean link, recover gently (+5%).
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(3), 20, ample_cwnd, 900, 2, 1),
            Some(41)
        );
        // Cooldown suppresses recovery before another 1.5 s has elapsed.
        assert_eq!(
            rate.sample(
                t_fail + Duration::from_millis(4_000),
                20,
                ample_cwnd,
                1_100,
                2,
                1
            ),
            None
        );
        assert_eq!(
            rate.sample(
                t_fail + Duration::from_millis(4_500),
                20,
                ample_cwnd,
                1_300,
                2,
                1
            ),
            Some(46)
        );
    }

    #[test]
    fn min_rtt_does_not_drift_upward_during_sustained_congestion() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        assert_eq!(rate.sample(t0, 10, 512 * 1024, 100, 0, 0), None);

        // Even 70 s later, a congested sample with 120 ms RTT and loss must NOT
        // overwrite the 10 ms `min_rtt` baseline.
        let t_late = t0 + Duration::from_secs(70);
        let _ = rate.sample(t_late, 120, 64 * 1024, 500, 20, 3);
        assert_eq!(rate.min_rtt_ms, Some(10));
        assert_eq!(rate.last_qdelay_ms, 110);

        // Once the link is genuinely clean (zero loss/congestion, RTT <= 100 ms)
        // after MIN_RTT_WINDOW, a true path baseline shift (e.g. 40 ms) is adopted.
        let _ = rate.sample(
            t_late + Duration::from_millis(250),
            40,
            512 * 1024,
            700,
            20,
            3,
        );
        assert_eq!(rate.min_rtt_ms, Some(40));
    }
}
