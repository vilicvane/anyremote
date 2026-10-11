#![windows_subsystem = "windows"]

use anyhow::{Result, ensure};
use anyremote_shell_preview_lab::{Command, Update, client, source, transport};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Cert {
        #[arg(long)]
        directory: PathBuf,
    },
    Source {
        #[arg(long, default_value_t = 0)]
        target_window: u64,
        #[arg(long, default_value_t = 0)]
        target_pid: u32,
        #[arg(long)]
        remote_display: bool,
        #[arg(long)]
        listen: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
        #[arg(long)]
        app_id: String,
        #[arg(long)]
        log: PathBuf,
        #[arg(long)]
        stop_event: String,
        #[arg(long)]
        monitor: bool,
        #[arg(long)]
        diagnostics: bool,
    },
    Client {
        #[arg(long)]
        connect: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
    Probe {
        #[arg(long)]
        connect: SocketAddr,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Optional source-relative left click after receiving the first image.
        #[arg(long, num_args = 2)]
        click: Vec<i32>,
        /// Bounded observation of the native Shell opening animation, only for diagnostics.
        #[arg(long, default_value_t = 0)]
        observe_ms: u64,
        #[arg(long, num_args = 2)]
        hover: Vec<i32>,
        #[arg(long)]
        drag_out: bool,
        #[arg(long)]
        disconnect_held: bool,
        #[arg(long)]
        hold_until_stopped: bool,
        #[arg(long)]
        stale: bool,
        #[arg(long)]
        reopen: bool,
    },
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(error) = run().await {
        let message = format!("{error:#}");
        eprintln!("{message}");
        // CLI failures remain diagnosable even when started without a console.
        let _ = std::fs::write(
            std::env::temp_dir().join("anyremote-shell-preview-error.txt"),
            &message,
        );
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    match Arguments::parse().command {
        Action::Cert { directory } => transport::certificates(&directory),
        Action::Source {
            target_window,
            target_pid,
            remote_display,
            listen,
            cert,
            key,
            token_file,
            app_id,
            log,
            stop_event,
            monitor,
            diagnostics,
        } => {
            ensure!(
                std::env::var("COMPUTERNAME").unwrap_or_default() == "ANYREMOTE-LAB",
                "source input is restricted to ANYREMOTE-LAB"
            );
            let token = std::fs::read_to_string(token_file)?;
            let endpoint = transport::listen(listen, &cert, &key)?;
            let (publish, updates) = tokio::sync::watch::channel(Arc::new(Update::status(
                "Ready; open a remote taskbar preview",
            )));
            let listener = endpoint.clone();
            let result = source::run(
                source::Options {
                    target_window,
                    target_pid,
                    remote_display,
                    app_id,
                    monitor,
                    log,
                    stop_event,
                    diagnostics,
                },
                publish,
                |controller| {
                    tokio::spawn(transport::serve(listener, token, controller, updates));
                },
            );
            endpoint.close(0_u8.into(), b"source stopped");
            endpoint.wait_idle().await;
            result
        }
        Action::Client {
            connect,
            cert,
            token_file,
        } => {
            let token = std::fs::read_to_string(token_file)?;
            let (endpoint, connection) = transport::connect(connect, &cert).await?;
            let (commands, incoming) = tokio::sync::mpsc::channel(64);
            let (publish, updates) = tokio::sync::watch::channel(Arc::new(Update::status(
                "Connected; hover this application's taskbar icon",
            )));
            let status = publish.clone();
            let task = tokio::spawn(async move {
                if let Err(error) = transport::client_io(connection, token, incoming, publish).await
                {
                    eprintln!("Client transport: {error:#}");
                    status
                        .send_replace(Arc::new(Update::status(format!("Disconnected: {error:#}"))));
                }
            });
            let result = client::run(commands, updates);
            endpoint.close(0_u8.into(), b"window closed");
            task.abort();
            result
        }
        Action::Probe {
            connect,
            cert,
            token_file,
            out,
            click,
            observe_ms,
            hover,
            drag_out,
            disconnect_held,
            hold_until_stopped,
            stale,
            reopen,
        } => {
            std::fs::create_dir_all(&out)?;
            let token = std::fs::read_to_string(token_file)?;
            let (endpoint, connection) = transport::connect(connect, &cert).await?;
            let (mut send, mut recv) = transport::open(&connection, &token).await?;
            let (latest, mut frames) = tokio::sync::watch::channel(Arc::new(Update::default()));
            let mut readers = tokio::task::JoinSet::new();
            readers.spawn(async move {
                loop {
                    latest.send_replace(Arc::new(transport::read_update(&mut recv).await?));
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            });
            transport::send_command(&mut send, &Command::Open).await?;
            let mut frame = tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    frames.changed().await?;
                    let update = frames.borrow_and_update().clone();
                    std::fs::write(out.join("last-status.txt"), &update.message)?;
                    if !update.bgra.is_empty() {
                        break Ok::<_, anyhow::Error>(update);
                    }
                }
            })
            .await??;
            if reopen {
                let old = frame.surface.as_ref().unwrap().generation;
                transport::send_command(&mut send, &Command::Open).await?;
                frame = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        frames.changed().await?;
                        let next = frames.borrow_and_update().clone();
                        if !next.bgra.is_empty()
                            && next.surface.as_ref().is_some_and(|s| s.generation != old)
                        {
                            return Ok::<_, anyhow::Error>(next);
                        }
                    }
                })
                .await??;
            }
            ensure!(
                observe_ms <= 10_000,
                "diagnostic observation is limited to ten seconds"
            );
            for pass in 0..if hover.len() == 2 { 2 } else { 1 } {
                if pass == 1 {
                    transport::send_command(
                        &mut send,
                        &Command::Move {
                            generation: frame.surface.as_ref().unwrap().generation,
                            x: hover[0],
                            y: hover[1],
                        },
                    )
                    .await?;
                }
                let observation = tokio::time::sleep(std::time::Duration::from_millis(observe_ms));
                tokio::pin!(observation);
                loop {
                    tokio::select! {
                        _ = &mut observation => break,
                        changed = frames.changed() => { changed?; let update=frames.borrow_and_update().clone(); if !update.bgra.is_empty() { frame=update; } }
                    }
                }
            }
            save_bmp(&out.join("preview.bmp"), &frame)?;
            std::fs::write(
                out.join("frame.json"),
                serde_json::to_vec_pretty(&serde_json::json!({
                    "surface":frame.surface,"width":frame.width,"height":frame.height,"sequence":frame.sequence,
                    "foreground":frame.foreground,"message":frame.message,"timestamp":frame.capture_timestamp_100ns,
                }))?,
            )?;
            if click.len() == 2 {
                let generation = frame.surface.as_ref().unwrap().generation - u64::from(stale);
                transport::send_command(
                    &mut send,
                    &Command::Move {
                        generation,
                        x: click[0],
                        y: click[1],
                    },
                )
                .await?;
                transport::send_command(
                    &mut send,
                    &Command::Button {
                        generation,
                        x: click[0],
                        y: click[1],
                        down: true,
                    },
                )
                .await?;
                if disconnect_held || hold_until_stopped {
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        loop {
                            frames.changed().await?;
                            if frames.borrow_and_update().pointer_pressed {
                                return Ok::<_, anyhow::Error>(());
                            }
                        }
                    })
                    .await??;
                    if hold_until_stopped {
                        std::fs::write(out.join("held.json"), b"{\"pointer_pressed\":true}")?;
                        tokio::time::timeout(
                            std::time::Duration::from_secs(30),
                            connection.closed(),
                        )
                        .await?;
                        return Ok(());
                    }
                    connection.close(0_u8.into(), b"diagnostic held disconnect");
                    endpoint.wait_idle().await;
                    return Ok(());
                }
                let (release_x, release_y) = if drag_out {
                    (-20, -20)
                } else {
                    (click[0], click[1])
                };
                transport::send_command(
                    &mut send,
                    &Command::Button {
                        generation,
                        x: release_x,
                        y: release_y,
                        down: false,
                    },
                )
                .await?;
                let mut result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        frames.changed().await?;
                        let update = frames.borrow_and_update().clone();
                        if update.sequence > frame.sequence {
                            return Ok::<_, anyhow::Error>(update);
                        }
                    }
                })
                .await??;
                // Diagnostic observation only: injection acknowledgement is not a
                // Shell action acknowledgement. Keep the lease while Explorer
                // processes the click, then inspect the fixture's independent log.
                let observation = tokio::time::sleep(std::time::Duration::from_millis(observe_ms));
                tokio::pin!(observation);
                loop {
                    tokio::select! {
                        _ = &mut observation => break,
                        changed = frames.changed() => { changed?; result = frames.borrow_and_update().clone(); }
                    }
                }
                if !result.bgra.is_empty() {
                    save_bmp(&out.join("after-click.bmp"), &result)?;
                }
                std::fs::write(
                    out.join("click.json"),
                    serde_json::to_vec_pretty(
                        &serde_json::json!({"foreground":result.foreground,"message":result.message}),
                    )?,
                )?;
            }
            transport::send_command(&mut send, &Command::Blur).await?;
            connection.close(0_u8.into(), b"probe done");
            endpoint.wait_idle().await;
            Ok(())
        }
    }
}

fn save_bmp(path: &std::path::Path, frame: &Update) -> Result<()> {
    let mut bytes = Vec::with_capacity(54 + frame.bgra.len());
    bytes.extend_from_slice(b"BM");
    bytes.extend_from_slice(&((54 + frame.bgra.len()) as u32).to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&54_u32.to_le_bytes());
    bytes.extend_from_slice(&40_u32.to_le_bytes());
    bytes.extend_from_slice(&(frame.width as i32).to_le_bytes());
    bytes.extend_from_slice(&(-(frame.height as i32)).to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&32_u16.to_le_bytes());
    bytes.extend_from_slice(&[0; 24]);
    bytes.extend_from_slice(&frame.bgra);
    std::fs::write(path, bytes)?;
    Ok(())
}
