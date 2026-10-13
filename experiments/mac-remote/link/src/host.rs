use crate::{framing, identity::Identity, transport::CloseOnDrop};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::BufReader,
    net::UnixStream,
    sync::{Semaphore, watch},
    task::JoinSet,
};

fn socket(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

pub async fn run(
    address: SocketAddr,
    identity: Identity,
    base: PathBuf,
    duration: u64,
) -> Result<()> {
    ensure!(
        !address.ip().is_unspecified(),
        "bind an explicit loopback or Tailnet IP, not a wildcard"
    );
    let endpoint = quinn::Endpoint::server(identity.server_config()?, address)?;
    println!(
        "{}",
        json!({"event":"host_ready","listen":endpoint.local_addr()?.to_string(),"pid":std::process::id(),"native_base":base,"codec":"jpeg","experimental":true})
    );
    let exclusive = Arc::new(Semaphore::new(1));
    let mut sessions = JoinSet::new();
    let deadline = async {
        if duration == 0 {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_secs(duration)).await;
    };
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = &mut deadline => break,
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if sessions.len() >= 8 { incoming.refuse(); continue; }
                let exclusive = exclusive.clone();
                let base = base.clone();
                sessions.spawn(async move {
                    let connection = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                    let _guard = CloseOnDrop(connection.clone());
                    let permit = exclusive.try_acquire_owned();
                    let (mut send, recv) = tokio::time::timeout(Duration::from_secs(10), connection.accept_bi()).await??;
                    let mut recv = BufReader::new(recv);
                    let hello = tokio::time::timeout(Duration::from_secs(10), framing::read_json(&mut recv)).await??;
                    ensure!(hello["type"] == "hello" && hello["protocol"] == "anyremote-mac-lab" && hello["version"] == 1, "wrong experiment handshake");
                    let Ok(_permit) = permit else {
                        framing::write_json(&mut send, &json!({"event":"link_rejected","error":"one native session is already connected"})).await?;
                        send.finish()?;
                        let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
                        return Ok::<_, anyhow::Error>(());
                    };
                    let pair = tokio::time::timeout(Duration::from_secs(5), async {
                        let control = UnixStream::connect(socket(&base, ".control.sock")).await?;
                        let frames = UnixStream::connect(socket(&base, ".frames.sock")).await?;
                        Ok::<_, anyhow::Error>((control, frames))
                    }).await.context("native socket pair deadline")??;
                    framing::write_json(&mut send, &json!({"event":"link_ready","protocol":"anyremote-mac-lab","version":1,"codec":"jpeg","native_paired":true})).await?;
                    println!("{}", json!({"event":"native_session_connected"}));
                    let result = forward(connection, recv, send, pair.0, pair.1).await;
                    println!("{}", json!({"event":"native_session_disconnected","reason":result.as_ref().err().map(|e|format!("{e:#}")),"cleanup":"native socket EOF; inspect native release receipt"}));
                    result
                });
            }
            result = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(result) = result {
                    match result { Ok(Ok(())) => (), Ok(Err(e)) => eprintln!("session: {e:#}"), Err(e) => eprintln!("session task: {e}") }
                }
            }
        }
    }
    endpoint.close(0u32.into(), b"host shutdown");
    sessions.abort_all();
    while sessions.join_next().await.is_some() {}
    endpoint.wait_idle().await;
    Ok(())
}

/// Each lane owns one socket half. Aborting all lanes drops both native sockets,
/// including when media fails before the control reader notices a disconnect.
async fn forward(
    connection: quinn::Connection,
    mut remote: BufReader<quinn::RecvStream>,
    mut send: quinn::SendStream,
    control: UnixStream,
    frames: UnixStream,
) -> Result<()> {
    let (native_read, mut native_write) = control.into_split();
    let mut native_read = BufReader::new(native_read);
    let mut frames = BufReader::new(frames);
    let (latest_tx, mut latest_rx) = watch::channel::<Option<Arc<framing::Frame>>>(None);
    let mut tasks = JoinSet::<Result<()>>::new();
    tasks.spawn(async move {
        loop {
            let request = framing::read_json(&mut remote).await?;
            framing::validate_request(&request)?;
            tokio::time::timeout(
                Duration::from_secs(5),
                framing::write_json(&mut native_write, &request),
            )
            .await??;
        }
    });
    tasks.spawn(async move {
        loop {
            let response = framing::read_json(&mut native_read).await?;
            tokio::time::timeout(
                Duration::from_secs(5),
                framing::write_json(&mut send, &response),
            )
            .await??;
        }
    });
    tasks.spawn(async move {
        loop {
            let frame = framing::read_frame(&mut frames).await?;
            latest_tx.send_replace(Some(Arc::new(frame)));
        }
    });
    let media_connection = connection.clone();
    tasks.spawn(async move {
        loop {
            latest_rx.changed().await?;
            let frame = latest_rx
                .borrow_and_update()
                .clone()
                .context("empty native frame")?;
            // One outstanding JPEG, plus one replaceable latest native frame.
            let mut stream = None;
            let delivered = tokio::time::timeout(Duration::from_secs(3), async {
                stream = Some(media_connection.open_uni().await?);
                let stream = stream.as_mut().unwrap();
                framing::write_frame(stream, &frame).await?;
                stream.finish()?;
                ensure!(stream.stopped().await?.is_none(), "JPEG rejected by viewer");
                Ok::<_, anyhow::Error>(())
            })
            .await;
            if !matches!(delivered, Ok(Ok(()))) {
                if let Some(stream) = &mut stream {
                    let _ = stream.reset(1u32.into());
                }
                if let Some(reason) = media_connection.close_reason() {
                    return Err(reason.into());
                }
                // Independent full JPEG: the next slot can be sent without recovery frames.
            }
        }
    });
    let result = tokio::select! {
        ended = tasks.join_next() => match ended {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(error.into()),
            None => Ok(()),
        },
        error = connection.closed() => Err(error.into()),
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::Client, identity};
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn quic_close_drops_both_native_sockets() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let temporary = tempfile::tempdir().unwrap();
            let directory = temporary.path().join("pair");
            identity::generate(&directory).unwrap();
            let server = Identity::load(&directory.join("server.json")).unwrap();
            let client_identity = Identity::load(&directory.join("client.json")).unwrap();
            let endpoint = quinn::Endpoint::server(
                server.server_config().unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let address = endpoint.local_addr().unwrap();
            let (host_control, mut native_control) = UnixStream::pair().unwrap();
            let (host_frames, mut native_frames) = UnixStream::pair().unwrap();
            let session = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, recv) = connection.accept_bi().await.unwrap();
                let mut recv = BufReader::new(recv);
                framing::read_json(&mut recv).await.unwrap();
                framing::write_json(&mut send, &json!({"event":"link_ready"}))
                    .await
                    .unwrap();
                let _ = forward(connection, recv, send, host_control, host_frames).await;
            });
            let client = Client::connect(address, &client_identity, Arc::new(|| {}))
                .await
                .unwrap();
            client
                .send(json!({"id":1,"op":"claim","control_generation":1}))
                .unwrap();
            assert_eq!(
                framing::read_json(&mut native_control).await.unwrap()["op"],
                "claim"
            );
            client.close();
            let mut byte = [0];
            assert_eq!(native_control.read(&mut byte).await.unwrap(), 0);
            assert_eq!(native_frames.read(&mut byte).await.unwrap(), 0);
            session.await.unwrap();
        })
        .await
        .unwrap();
    }
}
