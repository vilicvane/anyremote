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
    io::BufRead,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

pub(crate) mod outbox;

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
    let (audio, audio_receiver) = mpsc::channel(32);
    let mut media_sender = link.media_sender();
    let peer = link.peer_id.clone();
    let peer_for_status = peer.clone();
    let cancellation = Cancellation::new()?;
    let (events, control_output, input_output) = outbox::channel();
    let mut feedback = events.feedback();
    let feedback_sender = media_sender.clone();
    let (media, mut media_receiver) = mpsc::channel::<crate::runtime::VideoDelivery>(4);
    let (reply, response) = oneshot::channel();
    bridge
        .send(Message::Connect {
            peer,
            events,
            media,
            audio,
            microphone,
            cancellation: cancellation.clone(),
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
    let video_writer = async {
        // Pipeline video frame transmission across QUIC uni streams (bounded by
        // MediaSender's semaphore and per-attachment delivery credit) so capture
        // and encoding overlap with transport RTT instead of stop-and-wait lockstep.
        let mut in_flight: JoinSet<(u64, Result<()>)> = JoinSet::new();
        let mut closed = false;
        loop {
            tokio::select! {
                biased;
                Some(done) = in_flight.join_next(), if !in_flight.is_empty() => {
                    let (attachment, result) = done.context("video ack task panicked")?;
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
                }
                maybe_frame = media_receiver.recv(), if !closed => {
                    let Some(delivery) = maybe_frame else {
                        closed = true;
                        if in_flight.is_empty() {
                            break;
                        }
                        continue;
                    };
                    let attachment = delivery.frame.header.attachment;
                    match media_sender
                        .start_with_priority(
                            &delivery.frame,
                            delivery.high_priority,
                            Instant::now() + Duration::from_secs(2),
                        )
                        .await
                    {
                        Ok(ack) => {
                            in_flight.spawn(async move { (attachment, ack.await) });
                        }
                        Err(error) => {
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
    let outcome = tokio::select! {
        result=microphone_reader=>result,
        result=send_audio(audio_sender, audio_receiver)=>result,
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
) -> Result<()> {
    let mut writes = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            done = writes.join_next(), if !writes.is_empty() => {
                done.context("audio writer ended")?.context("audio writer panicked")?;
            }
            delivery = receiver.recv(), if writes.len() < anyremote_session::AudioSender::CAPACITY => {
                let Some(mut delivery) = delivery else { return Ok(()) };
                if Instant::now() >= delivery.expires || !*delivery.allowed.borrow_and_update() {
                    continue;
                }
                let started = tokio::select! {
                    biased;
                    _ = delivery.allowed.changed() => continue,
                    result = sender.start_app(&delivery.frame, delivery.expires) => result,
                };
                let Ok(acknowledgement) = started else { continue };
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
