use crate::transport::{self, Identity, Link, Message};
use anyhow::{Context, Result};
use std::{
    net::SocketAddr,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct View {
    link: Link,
    parser: vt100::Parser,
}

impl View {
    async fn connect(
        address: SocketAddr,
        identity: &Identity,
        columns: u16,
        rows: u16,
    ) -> Result<Self> {
        Ok(Self {
            link: transport::connect(address, identity, columns, rows).await?,
            parser: vt100::Parser::new(rows, columns, 1000),
        })
    }

    async fn input(&mut self, value: &str) -> Result<()> {
        transport::write_message(
            &mut self.link.send,
            &Message::Input(value.as_bytes().to_vec()),
        )
        .await
    }

    async fn until(&mut self, value: &str) -> Result<String> {
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let mut bytes = [0; transport::MAX_INPUT];
            loop {
                let text = self.parser.screen().contents();
                if text.contains(value) {
                    return Ok::<_, anyhow::Error>(text);
                }
                let count = self
                    .link
                    .recv
                    .read(&mut bytes)
                    .await?
                    .context("terminal closed")?;
                self.parser.process(&bytes[..count]);
            }
        })
        .await;
        result.with_context(|| {
            format!(
                "waiting for {value:?}; screen: {:?}",
                self.parser.screen().contents()
            )
        })?
    }

    async fn detach(mut self) -> Result<()> {
        transport::write_message(&mut self.link.send, &Message::Detach).await?;
        self.link.send.finish()?;
        tokio::time::timeout(Duration::from_secs(5), self.link.connection.closed()).await?;
        Ok(())
    }
}

pub async fn run(
    address: SocketAddr,
    identity: Identity,
    report: &Path,
    second_pane: Option<u32>,
) -> Result<()> {
    let token = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .to_string();
    let mut view = View::connect(address, &identity, 100, 30).await?;
    view.input(&format!(
        "PS1='AR_READY> '; AR_TEST_TOKEN={token}; printf '\\nHEL''LO_%s\\n' \"$AR_TEST_TOKEN\"\r"
    ))
    .await?;
    view.until(&format!("HELLO_{token}")).await?;

    let busy = View::connect(address, &identity, 100, 30).await;
    anyhow::ensure!(
        busy.is_err(),
        "second remote controller unexpectedly admitted"
    );
    eprintln!("PASS: authenticated Windows→Linux QUIC; one controller");
    if let Some(pane) = second_pane {
        let mut second = View {
            link: transport::connect_pane(address, &identity, 80, 24, Some(pane)).await?,
            parser: vt100::Parser::new(24, 80, 100),
        };
        second
            .input(&format!("printf 'OTHER''_{token}\\n'\r"))
            .await?;
        second.until(&format!("OTHER_{token}")).await?;
        second.detach().await?;
        eprintln!("PASS: independent concurrent pane connection");
    }

    view.input(&format!("printf '\\nUNI''CODE_{token}:中文😀\\n'\r"))
        .await?;
    view.until(&format!("UNICODE_{token}:中文😀")).await?;
    anyhow::ensure!(
        !view
            .parser
            .screen()
            .contents()
            .contains(&format!("OTHER_{token}")),
        "other pane output leaked"
    );
    // tmux's frontend consumes Ctrl+B. A direct pane must deliver it to
    // readline, where it moves the insertion point one character left.
    view.input(&format!("echo DIRECT_{token}_AB\u{2}Z\r"))
        .await?;
    view.until(&format!("DIRECT_{token}_AZB")).await?;
    view.input(&format!("bash -c 'trap \"exit 130\" INT; printf \"RUN_\"\"{token}\\n\"; read -r line'; printf '\\nINT''_{token}\\n'\r")).await?;
    view.until(&format!("RUN_{token}")).await?;
    view.input("\u{3}").await?;
    view.until(&format!("INT_{token}")).await?;

    // Leave a real full-screen program active, then reconnect with different
    // dimensions. tmux must recover its alternate-screen state without replay.
    view.input("vim -Nu NONE -n -i NONE\r").await?;
    view.until("VIM - Vi IMproved").await?;
    view.input(":set laststatus=2 statusline=SIZE:%{&lines}x%{&columns}\r")
        .await?;
    view.until("SIZE:30x100").await?;
    transport::write_message(&mut view.link.send, &Message::Resize(112, 35)).await?;
    view.parser.set_size(35, 112);
    // Vim updates &lines/&columns when its own PTY receives SIGWINCH.
    view.until("SIZE:35x112").await?;
    eprintln!("PASS: Unicode and application-observed PTY resize");
    view.input(&format!("iTMUX_FULLSCREEN_{token}")).await?;
    view.until(&format!("TMUX_FULLSCREEN_{token}")).await?;
    view.detach().await?;
    let mut view = View::connect(address, &identity, 120, 40).await?;
    view.until(&format!("TMUX_FULLSCREEN_{token}")).await?;
    view.until("SIZE:40x120").await?;
    view.input("\u{1c}\u{e}:q!\r").await?;
    view.until("AR_READY>").await?;
    view.input("printf '\\nPERSIST''_%s\\n' \"$AR_TEST_TOKEN\"\r")
        .await?;
    view.until(&format!("PERSIST_{token}")).await?;
    eprintln!("PASS: Ctrl+C, Vim redraw on reconnect, same shell state");

    // Closing QUIC without the application detach message must also release
    // the controller. closed() is not used as a remote processing acknowledgement;
    // the server is observed through a later independent attachment.
    view.link
        .connection
        .close(1u32.into(), b"probe abrupt disconnect");
    drop(view);
    // The network close is asynchronous. Probe retries only a busy lease,
    // bounded by a recovery deadline; no timer is used in the data path.
    let mut view = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match View::connect(address, &identity, 100, 30).await {
                Ok(view) => break Ok::<_, anyhow::Error>(view),
                Err(error) if error.to_string().contains("already has") => {
                    tokio::task::yield_now().await
                }
                Err(error) => break Err(error),
            }
        }
    })
    .await??;
    view.input("printf '\\nABRUPT''_%s\\n' \"$AR_TEST_TOKEN\"\r")
        .await?;
    view.until(&format!("ABRUPT_{token}")).await?;
    view.input("clear; printf 'AnyRemote Terminal: Windows -> QUIC -> Linux tmux\\n\\nTry: htop, vim, or shell commands.\\nResize this window to change the remote terminal size.\\nCtrl+] detaches; reopen to continue.\\n\\n'\r").await?;
    view.until("Ctrl+] detaches").await?;
    view.detach().await?;
    std::fs::write(
        report,
        serde_json::to_vec_pretty(&serde_json::json!({
            "success": true, "address": address.to_string(), "token": token, "concurrent_pane": second_pane,
            "checks": ["mutual TLS", "single controller per pane", "direct Ctrl+B input", "Unicode", "ordered resize", "Ctrl+C", "Vim full-screen reconnect", "same shell state", "abrupt QUIC disconnect recovery"]
        }))?,
    )?;
    eprintln!(
        "PASS: abrupt disconnect; report saved to {}",
        report.display()
    );
    Ok(())
}
