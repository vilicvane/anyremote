#[cfg(windows)]
mod console;
#[cfg(windows)]
mod console_probe;
mod probe;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
mod snapshot;
mod transport;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Parser)]
#[command(about = "Windows Terminal ↔ QUIC ↔ Linux tmux capability demo")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Creates a private CA and separate client/server TLS identities. Never overwrites files.
    Identity {
        #[arg(long)]
        directory: PathBuf,
    },
    /// Runs the Linux server as the current Unix user. Closing it retains tmux.
    Serve {
        #[arg(long, default_value = "127.0.0.1:44330")]
        listen: SocketAddr,
        #[arg(long)]
        identity: PathBuf,
        #[arg(long, default_value = "anyremote-terminal-demo")]
        socket: String,
        #[arg(long, default_value = "demo")]
        session: String,
        #[arg(long)]
        tmux_config: Option<PathBuf>,
    },
    /// Opens an interactive attachment in Windows Terminal; Ctrl+] detaches.
    Connect {
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        identity: PathBuf,
        /// tmux pane number (the numeric part of %N). Defaults to the first pane.
        #[arg(long)]
        pane: Option<u32>,
    },
    /// Runs the unattended protocol/tmux acceptance checks against a dedicated demo session.
    Probe {
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        identity: PathBuf,
        #[arg(long)]
        report: PathBuf,
        /// Optional second pane for concurrent-controller isolation checks.
        #[arg(long)]
        second_pane: Option<u32>,
    },
    /// Exercises the real Windows client inside a hidden ConPTY, without desktop input.
    #[cfg(windows)]
    ConsoleProbe {
        #[arg(long)]
        address: SocketAddr,
        #[arg(long)]
        identity: PathBuf,
        #[arg(long)]
        report: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Args::parse().command {
        Command::Identity { directory } => transport::generate(&directory)?,
        Command::Serve {
            listen,
            identity,
            socket,
            session,
            tmux_config,
        } => {
            #[cfg(target_os = "linux")]
            server::run(
                listen,
                transport::Identity::load(&identity)?,
                socket,
                session,
                tmux_config,
            )
            .await?;
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (listen, identity, socket, session, tmux_config);
                anyhow::bail!("serve requires Linux");
            }
        }
        Command::Connect {
            address,
            identity,
            pane,
        } => {
            #[cfg(windows)]
            console::run(address, transport::Identity::load(&identity)?, pane).await?;
            #[cfg(not(windows))]
            {
                let _ = (address, identity, pane);
                anyhow::bail!("interactive client currently requires Windows Terminal");
            }
        }
        Command::Probe {
            address,
            identity,
            report,
            second_pane,
        } => {
            probe::run(
                address,
                transport::Identity::load(&identity)?,
                &report,
                second_pane,
            )
            .await?
        }
        #[cfg(windows)]
        Command::ConsoleProbe {
            address,
            identity,
            report,
        } => console_probe::run(address, &identity, &report).await?,
    }
    Ok(())
}
