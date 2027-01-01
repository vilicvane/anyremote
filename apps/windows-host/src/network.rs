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
    collections::HashMap,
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

const _: () =
    assert!(VIDEO_DELIVERY_CHANNEL_CAPACITY > crate::media_delivery::ACTIVE_MAX_IN_FLIGHT as usize);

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
    #[cfg(test)]
    pub(crate) fn dummy() -> Self {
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
            quic_stats: Arc::new(|| "test".into()),
        }
    }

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
        #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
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

    pub(crate) fn on_audio_datagram(&self) {
        self.audio_sent.fetch_add(1, Ordering::Relaxed);
    }

    fn on_audio_finish(&self) {
        #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
        let _ = self
            .audio_in_flight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    pub(crate) fn on_audio_drop(&self) {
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
            audio_datagram: Some(audio_sender.clone()),
            microphone,
            cancellation: cancellation.clone(),
            telemetry: Some(Arc::clone(&telemetry)),
            result: reply,
        })
        .await?;
    let (id, superseded) = response
        .await
        .context("host rejected session registration")?;
    let superseded_conns: Vec<_> = {
        let mut live = live_connections.lock().unwrap_or_else(|e| e.into_inner());
        let old = superseded
            .iter()
            .filter_map(|old_id| live.remove(old_id))
            .collect();
        live.insert(id, connection.clone());
        old
    };
    for old_conn in superseded_conns {
        old_conn.close(0_u32.into(), b"superseded by reconnect");
    }
    if let Some(tracker) = &status_tracker {
        for &old_id in &superseded {
            tracker.client_disconnected(old_id);
        }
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
        let now_start = Instant::now();
        let mut rate = AdaptiveRateController::new(now_start);
        rate.seed_min_rtt(video_conn.stats().path.rtt.as_millis() as u64, now_start);
        let mut closed = false;
        let mut stats_window_start = Instant::now();
        let mut stats_window_frames: u64 = 0;
        let mut stats_window_bytes: u64 = 0;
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
                        PersistentAck::Superseded(attachment) => {
                            // The replacement keyframe is already being sent on a
                            // fresh stream; return pipeline credit without forcing
                            // a redundant second IDR or cliff-dropping bitrate.
                            persistent_in_flight = persistent_in_flight.saturating_sub(1);
                            video_telemetry.on_video_finish(false);
                            bridge
                                .send(Message::MediaSent {
                                    connection: id,
                                    attachment,
                                    delivered: true,
                                })
                                .await?;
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
                maybe_tx = media_receiver.recv(), if !closed && total_in_flight < media_sender.video_capacity() => {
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
                    let now = Instant::now();
                    if rate.is_sample_due(now) {
                        // Sample periodically while frames arrive and across
                        // idle gaps without running a standing idle timer.
                        sample_rate(&mut rate, &video_conn, &video_telemetry, &bridge, id).await;
                    }
                    stats_window_frames += 1;
                    stats_window_bytes += delivery.frame.h264.len() as u64;
                    let window_elapsed = now.saturating_duration_since(stats_window_start);
                    if window_elapsed >= Duration::from_secs(10) && stats_window_frames > 0 {
                        let secs = window_elapsed.as_secs_f64().max(0.001);
                        let fps = stats_window_frames as f64 / secs;
                        let avg_kb = (stats_window_bytes as f64 / stats_window_frames as f64) / 1024.0;
                        let mbps = (stats_window_bytes as f64 * 8.0) / (secs * 1_000_000.0);
                        crate::diagnostic!(
                            "host_stream_stats conn={id} win={secs:.1}s frames={stats_window_frames} fps={fps:.1} avg_kb={avg_kb:.1} mbps={mbps:.2} {}",
                            video_telemetry.summary(),
                        );
                        stats_window_start = now;
                        stats_window_frames = 0;
                        stats_window_bytes = 0;
                    }
                    let attachment = delivery.frame.header.attachment;
                    let rtt_ms = video_conn.stats().path.rtt.as_millis() as u64;
                    let deadline = now
                        + video_frame_timeout(rtt_ms, delivery.frame.header.keyframe);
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
    let microphone_route_dgram = microphone_route.clone();
    let microphone_reader = async {
        loop {
            let mut stream = connection.accept_uni().await?;
            let route = microphone_route.borrow_and_update().clone();
            if let Some(route) = route {
                // Bound the read and cancel it immediately on revocation or device loss.
                let packet = tokio::select! {
                    biased;
                    changed = microphone_route.changed() => {
                        changed.context("microphone authority ended")?;
                        None
                    }
                    packet = tokio::time::timeout(crate::audio::PACKET_AGE, async {
                        let pkt = anyremote_session::audio::read_packet(&mut stream).await?;
                        anyhow::ensure!(stream.read(&mut [0;1]).await?.is_none(), "trailing microphone bytes");
                        Ok::<_,anyhow::Error>(pkt)
                    }) => packet.ok().and_then(Result::ok),
                };
                if let Some(packet) = packet
                    && route.push_packet(packet).is_ok()
                {
                    continue;
                }
            }
            let _ = stream.stop(1u32.into());
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let microphone_datagram_reader = async {
        loop {
            let datagram = match connection.read_datagram().await {
                Ok(bytes) => bytes,
                Err(_) => {
                    // Connection closure is handled by `connection.closed()` in select!;
                    // park cleanly if datagrams are unsupported on this peer.
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            };
            let route = microphone_route_dgram.borrow().clone();
            if let Some(route) = route
                && let Ok(packets) = anyremote_session::audio::decode_opus_datagram_batch(&datagram)
            {
                for packet in packets {
                    let _ = route.push_packet(packet);
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let audio_telemetry = Arc::clone(&telemetry);
    let outcome = tokio::select! {
        result=microphone_reader=>result,
        result=microphone_datagram_reader=>result,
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
    Superseded(u64),
    Failed(u64, anyhow::Error),
    Retired,
}

struct ActivePersistentStream {
    writer: Option<anyremote_session::VideoStreamWriter>,
    ack_task: tokio::task::JoinHandle<()>,
}

impl ActivePersistentStream {
    fn from_sender(
        sender: anyremote_session::VideoStreamSender,
    ) -> (Self, mpsc::UnboundedReceiver<Result<Option<u64>>>) {
        let (writer, mut acks) = sender.split();
        let (ack_tx, ack_rx) = mpsc::unbounded_channel();
        // Dedicated reverse-ACK reader task guarantees ACK reception is never
        // starved when `writer.write_frame(...)` awaits QUIC flow control.
        let ack_task = tokio::spawn(async move {
            loop {
                match acks.recv_ack().await {
                    Ok(Some(mapping_id)) => {
                        if ack_tx.send(Ok(Some(mapping_id))).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = ack_tx.send(Ok(None));
                        break;
                    }
                    Err(err) => {
                        let _ = ack_tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        (
            Self {
                writer: Some(writer),
                ack_task,
            },
            ack_rx,
        )
    }

    fn finish_cleanly(mut self) {
        if let Some(writer) = self.writer.take() {
            writer.finish();
        }
        self.ack_task.abort();
    }
}

impl Drop for ActivePersistentStream {
    fn drop(&mut self) {
        self.ack_task.abort();
    }
}

async fn run_persistent_video_stream(
    attachment: u64,
    conn: anyremote_session::passkey::Connection,
    mut rx: mpsc::Receiver<PersistentVideoCmd>,
    ack_tx: mpsc::UnboundedSender<PersistentAck>,
) {
    let mut stream: Option<ActivePersistentStream> = None;
    let mut stream_ack_rx: Option<mpsc::UnboundedReceiver<Result<Option<u64>>>> = None;
    let mut write_task: Option<
        tokio::task::JoinHandle<Result<anyremote_session::VideoStreamWriter>>,
    > = None;
    let mut pending = PendingVideoQueue::default();

    let abort_stream =
        |stream: &mut Option<ActivePersistentStream>,
         stream_ack_rx: &mut Option<mpsc::UnboundedReceiver<Result<Option<u64>>>>,
         write_task: &mut Option<
            tokio::task::JoinHandle<Result<anyremote_session::VideoStreamWriter>>,
        >| {
            if let Some(task) = write_task.take() {
                task.abort();
            }
            stream_ack_rx.take();
            stream.take();
        };

    let reset_stream =
        |stream: &mut Option<ActivePersistentStream>,
         stream_ack_rx: &mut Option<mpsc::UnboundedReceiver<Result<Option<u64>>>>,
         write_task: &mut Option<
            tokio::task::JoinHandle<Result<anyremote_session::VideoStreamWriter>>,
        >,
         pending: &mut PendingVideoQueue,
         reason: &str| {
            abort_stream(stream, stream_ack_rx, write_task);
            for _ in 0..pending.drain_count() {
                let _ = ack_tx.send(PersistentAck::Failed(
                    attachment,
                    anyhow::anyhow!("{reason}"),
                ));
            }
        };

    loop {
        let next_deadline = pending.next_deadline();
        let can_accept_cmd =
            write_task.is_none() && stream.as_ref().is_none_or(|s| s.writer.is_some());
        let has_write_task = write_task.is_some();
        tokio::select! {
            biased;
            ack_res = async {
                match stream_ack_rx.as_mut() {
                    Some(ack_rx) => match ack_rx.recv().await {
                        Some(res) => res,
                        None => Ok(None),
                    },
                    None => std::future::pending().await,
                }
            } => {
                match ack_res {
                    Ok(Some(mapping_id)) => {
                        match pending.on_ack(mapping_id, Instant::now()) {
                            AckMatch::Delivered => {
                                let _ = ack_tx.send(PersistentAck::Delivered(attachment));
                            }
                            AckMatch::Mismatch { expected } => {
                                reset_stream(
                                    &mut stream,
                                    &mut stream_ack_rx,
                                    &mut write_task,
                                    &mut pending,
                                    &format!(
                                        "persistent video ACK mismatch: expected {expected}, got {mapping_id}"
                                    ),
                                );
                            }
                            AckMatch::Empty => {
                                abort_stream(&mut stream, &mut stream_ack_rx, &mut write_task);
                            }
                        }
                    }
                    Ok(None) => {
                        reset_stream(
                            &mut stream,
                            &mut stream_ack_rx,
                            &mut write_task,
                            &mut pending,
                            "receiver closed persistent video stream",
                        );
                    }
                    Err(err) => {
                        reset_stream(
                            &mut stream,
                            &mut stream_ack_rx,
                            &mut write_task,
                            &mut pending,
                            &format!("persistent video ack error: {err:#}"),
                        );
                    }
                }
            }
            write_done = async {
                match write_task.as_mut() {
                    Some(task) => task.await,
                    None => std::future::pending().await,
                }
            }, if has_write_task => {
                write_task = None;
                match write_done {
                    Ok(Ok(writer)) => {
                        if let Some(active) = stream.as_mut() {
                            active.writer = Some(writer);
                        }
                    }
                    Ok(Err(err)) => {
                        reset_stream(
                            &mut stream,
                            &mut stream_ack_rx,
                            &mut write_task,
                            &mut pending,
                            &format!("persistent video write failed: {err:#}"),
                        );
                    }
                    Err(join_err) => {
                        reset_stream(
                            &mut stream,
                            &mut stream_ack_rx,
                            &mut write_task,
                            &mut pending,
                            &format!("persistent video writer task ended: {join_err}"),
                        );
                    }
                }
            }
            _ = async {
                match next_deadline {
                    Some(dl) => tokio::time::sleep_until(dl.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                reset_stream(
                    &mut stream,
                    &mut stream_ack_rx,
                    &mut write_task,
                    &mut pending,
                    "media transmission deadline expired",
                );
            }
            cmd = rx.recv(), if can_accept_cmd => {
                match cmd {
                    None | Some(PersistentVideoCmd::Retire) => {
                        if let Some(task) = write_task.take() {
                            task.abort();
                        }
                        stream_ack_rx.take();
                        if let Some(active) = stream.take()
                            && pending.is_empty()
                        {
                            active.finish_cleanly();
                        }
                        for _ in 0..pending.drain_count() {
                            let _ = ack_tx.send(PersistentAck::Retired);
                        }
                        return;
                    }
                    Some(PersistentVideoCmd::Frame {
                        frame,
                        high_priority,
                        deadline,
                    }) => {
                        let now = Instant::now();
                        let mapping_id = frame.header.mapping_id;
                        let is_keyframe = frame.header.keyframe;
                        if is_keyframe && pending.should_supersede_for_keyframe(now) {
                            abort_stream(&mut stream, &mut stream_ack_rx, &mut write_task);
                            for _ in 0..pending.drain_count() {
                                let _ = ack_tx.send(PersistentAck::Superseded(attachment));
                            }
                            crate::diagnostic!(
                                "stalled video epoch superseded by incoming keyframe: attachment={attachment}"
                            );
                        }
                        if stream.is_none() {
                            match anyremote_session::VideoStreamSender::open_with_order(
                                &conn,
                                high_priority,
                                attachment,
                                deadline,
                            )
                            .await
                            {
                                Ok(opened) => {
                                    let (active, ack_rx) =
                                        ActivePersistentStream::from_sender(opened);
                                    stream = Some(active);
                                    stream_ack_rx = Some(ack_rx);
                                }
                                Err(err) => {
                                    let _ = ack_tx.send(PersistentAck::Failed(attachment, err));
                                    continue;
                                }
                            }
                        }
                        // Each pipelined write keeps its own deadline rather than
                        // inheriting `pending.front()`'s expiring deadline; front
                        // expiry is already enforced by the select loop's
                        // `next_deadline` timer arm if the oldest frame truly stalls.
                        pending.push(mapping_id, now, deadline);
                        let active = stream.as_mut().expect("opened above");
                        let mut writer = active.writer.take().expect("writer idle");
                        writer.set_priority(high_priority);
                        write_task = Some(tokio::spawn(async move {
                            writer.write_frame(*frame, deadline).await?;
                            Ok(writer)
                        }));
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

use anyremote_windows_host::media_policy::{
    AckMatch, AdaptiveRateController, PendingVideoQueue, video_frame_timeout,
};

#[cfg(test)]
mod rate_tests {
    use super::*;
    use anyremote_windows_host::media_policy::{
        ACK_PROGRESS_GRACE, MAX_PIPELINED_FRAME_AGE, STALLED_EPOCH_SUPERSEDE_AGE,
    };

    #[test]
    fn adaptive_rate_controller_handles_jitter_cwnd_backoff_holdoff_and_slow_recovery() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        let ample_cwnd = 512 * 1024;
        assert_eq!(rate.sample(t0, 10, ample_cwnd, 100, 0, 0), None);

        // Routine Tailscale/Wi-Fi jitter (1-2 samples = 250-500 ms) or lone
        // wireless micro-drop while cwnd is ample must NOT reduce bitrate.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(250), 65, ample_cwnd, 200, 1, 1),
            None
        );
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(500), 125, ample_cwnd, 300, 1, 1),
            None
        );
        // Sustained queueing delay (>= RTT-aware threshold across 3 consecutive
        // samples = 750 ms) backs off -25% (100 -> 75).
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(750), 125, ample_cwnd, 400, 1, 1),
            Some(75)
        );
        // A single-sample cwnd dip + queue delay must NOT trigger a cliff drop,
        // whereas two consecutive low-capacity congestion samples back off
        // cleanly while respecting the cwnd pacing cap (80 KB @ 40 ms -> 42%).
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(1_000), 40, 80_000, 500, 3, 2),
            None
        );
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(1_250), 40, 80_000, 600, 5, 3),
            Some(42)
        );
        // Delivery failure cuts -25% (42 -> 31), arms a 3 s recovery holdoff,
        // and deduplicates cascaded cancellations from the same stream reset.
        let t_fail = t0 + Duration::from_millis(1_300);
        assert_eq!(rate.on_delivery_failure(t_fail), Some(31));
        for extra in 1..=5u64 {
            assert_eq!(
                rate.on_delivery_failure(t_fail + Duration::from_millis(extra)),
                None,
                "cascaded reset failures must not cliff-drop bitrate"
            );
        }

        // Clean samples during the 3 s holdoff must NOT ramp back up prematurely.
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(2), 20, ample_cwnd, 900, 5, 3),
            None
        );
        // Once holdoff + 1 s cooldown elapse on a clean link, recover cleanly (+10%).
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(3), 20, ample_cwnd, 1_100, 5, 3),
            Some(41)
        );
        // Cooldown suppresses recovery before another 1 s has elapsed.
        assert_eq!(
            rate.sample(
                t_fail + Duration::from_millis(3_500),
                20,
                ample_cwnd,
                1_300,
                5,
                3
            ),
            None
        );
        assert_eq!(
            rate.sample(
                t_fail + Duration::from_millis(4_000),
                20,
                ample_cwnd,
                1_500,
                5,
                3
            ),
            Some(51)
        );
    }

    #[test]
    fn low_rtt_lan_cwnd_does_not_deadlock_recovery_or_false_backoff() {
        let t0 = Instant::now();
        let mut rate = AdaptiveRateController::new(t0);
        assert_eq!(rate.sample(t0, 6, 192 * 1024, 100, 0, 0), None);
        // 131 KiB cwnd at 12 ms RTT = 87 Mbps: healthy LAN cwnd with lone
        // wireless micro-loss (qd = 6 ms < clean_qdelay) must never back off.
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(250), 12, 131_072, 300, 1, 1),
            None
        );
        assert_eq!(
            rate.sample(t0 + Duration::from_millis(500), 12, 131_072, 500, 2, 2),
            None
        );
        assert_eq!(rate.scale_pct, 100);

        // After a real failure, idle recovery at 131 KiB cwnd must NOT deadlock!
        let t_fail = t0 + Duration::from_millis(600);
        assert_eq!(rate.on_delivery_failure(t_fail), Some(75));
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(3), 6, 131_072, 500, 2, 2),
            Some(85)
        );
        assert_eq!(
            rate.sample(t_fail + Duration::from_secs(4), 6, 131_072, 500, 2, 2),
            Some(95)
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

    #[test]
    fn pipelined_frames_recover_without_reset_spiral_after_wifi_hiccup() {
        let t0 = Instant::now();
        let mut queue = PendingVideoQueue::default();
        for i in 0..5u64 {
            let enq = t0 + Duration::from_millis(i * 17);
            queue.push(100 + i, enq, enq + video_frame_timeout(12, i == 0));
        }
        // Keyframe 100 takes 1,100 ms during a heavy Wi-Fi roam, then ACKs.
        let ack_time = t0 + Duration::from_millis(1_100);
        assert!(matches!(queue.on_ack(100, ack_time), AckMatch::Delivered));
        // Next pipelined frame (101, original deadline t0 + 1217ms) receives
        // bounded forward-progress grace (to t0 + 1700ms) so draining ACKs do
        // not trigger a spurious stream reset.
        let next_dl = queue.next_deadline().expect("frame 101 pending");
        assert!(next_dl >= ack_time + ACK_PROGRESS_GRACE);
        assert!(next_dl <= t0 + Duration::from_millis(17) + MAX_PIPELINED_FRAME_AGE);

        // Remaining frames drain cleanly without resetting.
        for i in 1..5u64 {
            assert!(matches!(
                queue.on_ack(100 + i, ack_time + Duration::from_millis(i * 25)),
                AckMatch::Delivered
            ));
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn keyframe_supersede_waits_for_true_stall_age() {
        let t0 = Instant::now();
        let mut queue = PendingVideoQueue::default();
        queue.push(1, t0, t0 + video_frame_timeout(10, false));
        // Routine 250 ms Wi-Fi jitter must NOT supersede the live stream.
        assert!(!queue.should_supersede_for_keyframe(t0 + Duration::from_millis(250)));
        assert!(!queue.should_supersede_for_keyframe(t0 + Duration::from_millis(799)));
        // A truly stalled epoch (>= 800 ms without ACK) yields cleanly to a keyframe.
        assert!(queue.should_supersede_for_keyframe(t0 + STALLED_EPOCH_SUPERSEDE_AGE));
    }
}
