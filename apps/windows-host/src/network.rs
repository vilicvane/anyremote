use crate::runtime::{Bridge, Message};
use anyhow::{Context, Result};
use anyremote_session::{ControlRequest, InputRequest, Link, Server, read_message, write_message};
use anyremote_windows_video::Cancellation;
use std::{
    io::BufRead,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

pub(crate) mod outbox;

pub(crate) async fn serve(server: Server, bridge: Bridge) -> Result<()> {
    bridge.send(Message::Listening).await?;
    println!(
        "{}",
        serde_json::json!({"event":"ready","pid":std::process::id(),"listen":server.local_addr()?.to_string(),"session_id":bridge.session_id,"windows":bridge.targets})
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
    // Accept includes TLS and channel negotiation. Keep that future alive when an
    // unrelated client finishes; dropping it would close the pending connection.
    let mut accepting = Box::pin(server.accept());
    loop {
        tokio::select! {
            _=bridge.stopped()=>break,
            _=tokio::signal::ctrl_c()=>break,
            _=&mut quit=>break,
            accepted=&mut accepting=>{
                match accepted {
                    Ok(link)=>{
                        if clients.len()>=16 {link.connection.close(1_u32.into(),b"host connection limit");}
                        else {clients.spawn(client(link,bridge.clone()));}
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
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    Ok(())
}

async fn client(link: Link, bridge: Bridge) -> Result<()> {
    let connection = link.connection.clone();
    let audio_sender = link.audio_sender();
    let (microphone, mut microphone_route) =
        tokio::sync::watch::channel::<Option<crate::microphone::Route>>(None);
    let (audio, audio_receiver) = mpsc::channel(4);
    let mut media_sender = link.media_sender();
    let peer = link.peer_id.clone();
    let cancellation = Cancellation::new()?;
    let (events, control_output, input_output) = outbox::channel();
    let mut feedback = events.feedback();
    let feedback_sender = media_sender.clone();
    let (media, mut media_receiver) = mpsc::channel::<anyremote_session::media::VideoFrame>(1);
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
            if let Some(packet) = packet {
                if let Err(error) = feedback_sender
                    .send_feedback(&packet, Instant::now() + Duration::from_secs(2))
                    .await
                {
                    crate::diagnostic!("drag feedback stream: {error:#}");
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let video_writer = async {
        while let Some(frame) = media_receiver.recv().await {
            let result = media_sender
                .send(&frame, Instant::now() + Duration::from_secs(2))
                .await;
            bridge
                .send(Message::MediaSent {
                    connection: id,
                    attachment: frame.header.attachment,
                    delivered: result.is_ok(),
                })
                .await?;
            if let Err(error) = result {
                crate::diagnostic!("media frame discarded; IDR requested: {error:#}");
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let exchanges = async {
        use anyremote_session::exchange::{Status, Stream};
        loop {
            let mut stream = Stream::accept(&connection).await?;
            let Ok(Ok(request)) =
                tokio::time::timeout(Duration::from_secs(5), stream.request()).await
            else {
                continue;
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
            let _ = anyremote_windows_exchange::server(
                stream,
                request.direction,
                permit.native,
                permit.scope,
                verify,
            )
            .await;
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
        result=control_reader=>result,
        result=input_reader=>result,
        result=control_writer=>result,
        result=input_writer=>result,
        result=video_writer=>result,
        result=feedback_writer=>result,
        _=connection.closed()=>Ok(()),
    };
    let _ = cancellation.cancel();
    connection.close(0_u32.into(), b"session closed");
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
            Duration::from_secs(5),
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
