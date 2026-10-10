use crate::transport::{self, Identity, Message};
use anyhow::{Context, Result};
use anyremote_terminal::linux::{
    Name, Size, Tmux,
    control::{Control, Event, PaneId},
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

type Leases = Arc<Mutex<HashSet<PaneId>>>;
struct Lease {
    panes: Leases,
    pane: PaneId,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.panes.lock().unwrap().remove(&self.pane);
    }
}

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
    let leases = Leases::default();
    let admissions = Arc::new(Semaphore::new(16));
    let mut tasks = JoinSet::new();
    eprintln!(
        "Listening on {}. Direct tmux panes in session: {}",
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
                let (leases, tmux, session) = (leases.clone(), tmux.clone(), session.clone());
                tasks.spawn(async move {
                    let _admission = admission;
                    let result = async {
                        let connection = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                        let result = handle(&connection, leases, tmux, session).await;
                        connection.close(if result.is_ok() {0u32.into()} else {1u32.into()}, b"attachment ended");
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
    leases: Leases,
    tmux: Tmux,
    session: Name,
) -> Result<()> {
    let (mut send, mut recv, size, requested) =
        tokio::time::timeout(Duration::from_secs(10), async {
            let (send, mut recv) = connection.accept_bi().await?;
            let mut header = [0; 3];
            recv.read_exact(&mut header).await?;
            anyhow::ensure!(header == [b'A', b'T', 1], "invalid protocol header");
            let Message::Resize(columns, rows) = transport::read_message(&mut recv).await? else {
                anyhow::bail!("expected size");
            };
            let Message::Select(pane) = transport::read_message(&mut recv).await? else {
                anyhow::bail!("expected pane selection");
            };
            Ok::<_, anyhow::Error>((send, recv, Size::new(columns, rows)?, pane))
        })
        .await
        .context("attachment request timed out")??;
    let mut control =
        tokio::time::timeout(Duration::from_secs(10), tmux.control(&session)).await??;
    let result = async {
        let panes = control.list_panes().await?;
        let pane = requested
            .map(PaneId)
            .or_else(|| panes.first().map(|p| p.id))
            .context("session has no panes")?;
        let lease = {
            let mut held = leases.lock().unwrap();
            held.insert(pane).then(|| Lease {
                panes: leases.clone(),
                pane,
            })
        };
        let Some(_lease) = lease else {
            send.write_all(&[1]).await?;
            send.finish()?;
            let _ = send.stopped().await;
            return Ok(());
        };
        let initial = tokio::time::timeout(Duration::from_secs(10), async {
            control.select_output(pane).await?;
            control.resize_single_pane(pane, size).await?;
            control.snapshot(pane).await
        })
        .await
        .context("pane initialization timed out")?;
        let snapshot = match initial {
            Ok(snapshot) => snapshot,
            Err(error) => {
                send.write_all(&[2]).await?;
                return Err(error.into());
            }
        };
        send.write_all(&[0]).await?;
        send.write_all(format!("\x1b]0;AnyRemote - Linux {pane}\x07").as_bytes())
            .await?;
        send.write_all(&crate::snapshot::render(&snapshot)).await?;
        eprintln!(
            "attached direct pane {pane} at {}x{}",
            size.columns(),
            size.rows()
        );
        let (tx, mut rx) = mpsc::channel(8);
        let input = async {
            loop {
                let message = transport::read_message(&mut recv).await?;
                let detach = matches!(message, Message::Detach);
                tx.send(message).await?;
                if detach {
                    break;
                }
            }
            std::future::pending::<Result<()>>().await
        };
        let output = forward(&mut control, pane, &mut rx, &mut send);
        tokio::select! {
            result = input => result,
            result = output => result,
            error = connection.closed() => Err(error.into()),
        }
    }
    .await;
    control.detach().await?;
    let _ = send.finish();
    result
}

async fn forward(
    control: &mut Control,
    pane: PaneId,
    rx: &mut mpsc::Receiver<Message>,
    send: &mut quinn::SendStream,
) -> Result<()> {
    loop {
        tokio::select! {
            event = control.next_event() => match event? {
                Event::Output { pane: source, bytes } if source == pane => send.write_all(&bytes).await?,
                Event::Exit(reason) => anyhow::bail!("tmux control exited: {}", String::from_utf8_lossy(&reason)),
                Event::Notification(line) if line.starts_with(b"%window-close ") || line.starts_with(b"%layout-change ") => {
                    // Topology is event-driven. Do not silently follow tmux's new
                    // active pane if the selected program/window disappeared.
                    anyhow::ensure!(control.list_panes().await?.iter().any(|p| p.id == pane), "selected pane closed");
                }
                _ => (),
            },
            message = rx.recv() => match message.context("input channel closed")? {
                Message::Input(bytes) => control.input(pane, &bytes).await?,
                Message::Resize(columns, rows) => {
                    control.resize_single_pane(pane, Size::new(columns, rows)?).await?;
                    let snapshot = control.snapshot(pane).await?;
                    send.write_all(&crate::snapshot::render(&snapshot)).await?;
                }
                Message::Detach => return Ok(()),
                Message::Select(_) => anyhow::bail!("pane selection is fixed for one connection"),
            }
        }
    }
}
