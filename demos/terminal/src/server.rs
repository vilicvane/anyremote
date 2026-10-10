use crate::transport::{self, Identity, Message};
use anyhow::{Context, Result};
use anyremote_terminal::linux::{Name, Size, Tmux};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, task::JoinSet};

pub async fn run(
    address: SocketAddr,
    identity: Identity,
    socket: String,
    session: String,
    configuration: Option<std::path::PathBuf>,
) -> Result<()> {
    let endpoint = transport::listen(address, &identity)?;
    let mut tmux = Tmux::new(Name::new(socket)?);
    if let Some(path) = configuration {
        tmux = tmux.with_configuration(path);
    }
    let session = Name::new(session)?;
    let controller = Arc::new(Semaphore::new(1));
    let admissions = Arc::new(Semaphore::new(16));
    let mut tasks = JoinSet::new();
    eprintln!(
        "Listening on {}. tmux session: {}",
        endpoint.local_addr()?,
        session.as_str()
    );
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result { eprintln!("connection task: {error}"); }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                let Ok(admission) = admissions.clone().try_acquire_owned() else { incoming.refuse(); continue; };
                let (controller, tmux, session) = (controller.clone(), tmux.clone(), session.clone());
                tasks.spawn(async move {
                    let _admission = admission;
                    let result = async {
                        let connection = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                        let result = handle(&connection, controller, tmux, session).await;
                        connection.close(if result.is_ok() { 0u32.into() } else { 1u32.into() }, b"attachment ended");
                        result
                    }.await;
                    if let Err(error) = result { eprintln!("attachment ended: {error:#}"); }
                });
            }
        }
    }
    endpoint.close(0u32.into(), b"server stopped; tmux retained");
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn handle(
    connection: &quinn::Connection,
    controller: Arc<Semaphore>,
    tmux: Tmux,
    session: Name,
) -> Result<()> {
    let (mut send, mut recv, size) = tokio::time::timeout(Duration::from_secs(10), async {
        let (send, mut recv) = connection.accept_bi().await?;
        let mut header = [0; 3];
        recv.read_exact(&mut header).await?;
        anyhow::ensure!(header == [b'A', b'T', 1], "invalid protocol header");
        let Message::Resize(columns, rows) = transport::read_message(&mut recv).await? else {
            anyhow::bail!("expected initial size");
        };
        Ok::<_, anyhow::Error>((send, recv, Size::new(columns, rows)?))
    })
    .await
    .context("attachment request timed out")??;
    let Ok(_controller) = controller.try_acquire_owned() else {
        send.write_all(&[1]).await?;
        send.finish()?;
        let _ = send.stopped().await;
        return Ok(());
    };
    let attachment = tmux.attach(&session, size)?;
    // Every error after spawn still runs detach; the tmux client is reaped.
    let result = async {
        send.write_all(&[0]).await?;
        let pty = attachment.pty();
        eprintln!(
            "attached {} at {}x{}",
            session.as_str(),
            size.columns(),
            size.rows()
        );
        let input = async {
            loop {
                match transport::read_message(&mut recv).await? {
                    Message::Input(bytes) => pty.write_all(&bytes).await?,
                    Message::Resize(columns, rows) => pty.resize(Size::new(columns, rows)?)?,
                    Message::Detach => return Ok::<_, anyhow::Error>(()),
                }
            }
        };
        let output = async {
            let mut buffer = [0; 16 * 1024];
            loop {
                let count = pty.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<_, anyhow::Error>(());
                }
                send.write_all(&buffer[..count]).await?;
            }
        };
        // Keep the input parser alive while output is flowing; cancelling a
        // partially read framed message would corrupt the stream.
        tokio::select! {
            result = input => result,
            result = output => result,
            error = connection.closed() => Err(error.into()),
        }
    }
    .await;
    attachment.detach().await?;
    eprintln!("detached {}; shell retained", session.as_str());
    let _ = send.finish();
    result
}
