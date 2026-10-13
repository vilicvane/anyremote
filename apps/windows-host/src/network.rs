use crate::runtime::{Bridge, Message};
use anyhow::{Context, Result};
use anyremote_session::{
    ControlRequest, InputRequest, Link, Server, ServerEvent, read_message, write_message,
};
use anyremote_windows_video::Cancellation;
use std::{
    io::BufRead,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

pub(crate) async fn serve(server: Server, bridge: Bridge) -> Result<()> {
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
            _=tokio::signal::ctrl_c()=>break,
            _=&mut quit=>break,
            accepted=&mut accepting=>{
                match accepted {
                    Ok(link)=>{
                        if clients.len()>=16 {link.connection.close(1_u32.into(),b"host connection limit");}
                        else {clients.spawn(client(link,bridge.clone()));}
                    }
                    Err(error)=>eprintln!("{}",serde_json::json!({"event":"accept_error","error":error.to_string()})),
                }
                accepting=Box::pin(server.accept());
            },
            ended=clients.join_next(),if !clients.is_empty()=>if let Some(result)=ended {
                match result {Ok(Ok(()))=>{},Ok(Err(error))=>eprintln!("client ended: {error:#}"),Err(error)=>eprintln!("client task failed: {error}")}
            },
        }
    }
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    Ok(())
}

async fn client(link: Link, bridge: Bridge) -> Result<()> {
    let connection = link.connection.clone();
    let mut media_sender = link.media_sender();
    let peer = link.peer_id.clone();
    let cancellation = Cancellation::new()?;
    let (events, mut event_receiver) = mpsc::channel(128);
    let (media, mut media_receiver) = mpsc::channel::<anyremote_session::media::VideoFrame>(1);
    let (reply, response) = oneshot::channel();
    bridge
        .send(Message::Connect {
            peer,
            events,
            media,
            cancellation: cancellation.clone(),
            result: reply,
        })
        .await?;
    let id = response
        .await
        .context("host rejected session registration")?;
    let mut control_send = link.control.send;
    let mut control_receive = link.control.recv;
    let mut input_send = link.input.send;
    let mut input_receive = link.input.recv;
    let (control_events, mut control_output) = mpsc::channel(64);
    let (input_events, mut input_output) = mpsc::channel(64);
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
    let route = async {
        while let Some(event) = event_receiver.recv().await {
            let input = matches!(
                &event,
                ServerEvent::InputAck { .. }
                    | ServerEvent::Error {
                        code: anyremote_session::ErrorCode::InputRejected,
                        ..
                    }
            );
            if input {
                input_events
                    .try_send(event)
                    .context("input reply queue is full or closed")?;
            } else {
                control_events
                    .try_send(event)
                    .context("control reply queue is full or closed")?;
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let control_writer = async {
        while let Some(event) = control_output.recv().await {
            tokio::time::timeout(
                Duration::from_secs(5),
                write_message(&mut control_send, &event),
            )
            .await
            .context("control reply deadline")??;
        }
        Ok::<(), anyhow::Error>(())
    };
    let input_writer = async {
        while let Some(event) = input_output.recv().await {
            tokio::time::timeout(
                Duration::from_secs(5),
                write_message(&mut input_send, &event),
            )
            .await
            .context("input reply deadline")??;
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
                eprintln!("media frame discarded; IDR requested: {error:#}");
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let outcome = tokio::select! {
        result=control_reader=>result,
        result=input_reader=>result,
        result=route=>result,
        result=control_writer=>result,
        result=input_writer=>result,
        result=video_writer=>result,
        _=connection.closed()=>Ok(()),
    };
    let _ = cancellation.cancel();
    connection.close(0_u32.into(), b"session closed");
    bridge.send(Message::Disconnect { connection: id }).await?;
    outcome
}
