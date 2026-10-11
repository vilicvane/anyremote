//! Hold a real connection while the lab controller ends its remote session.
//! The launcher stops the session after observing ready.json. No input is injected.
use anyhow::{Context, Result, ensure};
use anyremote_shell_preview_lab::{Command, transport};
use std::{path::PathBuf, time::Duration};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let address = args.next().context("address")?.parse()?;
    let certificate = PathBuf::from(args.next().context("certificate path")?);
    let token = std::fs::read_to_string(args.next().context("token path")?)?;
    let out = PathBuf::from(args.next().context("output directory")?);
    std::fs::create_dir(&out)?;
    let (endpoint, connection) = transport::connect(address, &certificate).await?;
    let (mut send, mut recv) = transport::open(&connection, &token).await?;
    transport::send_command(&mut send, &Command::Configure { dpi: 192 }).await?;
    let result = tokio::time::timeout(Duration::from_secs(75), async {
        let mut ready = false;
        loop {
            let update = transport::read_update(&mut recv).await?;
            if let Some(reason) = update.unavailable {
                ensure!(ready, "source ended before reaching native DPI");
                ensure!(update.app.is_none() && update.surface.is_none());
                ensure!(update.bgra.is_empty() && !update.pointer_pressed);
                std::fs::write(
                    out.join("result.json"),
                    serde_json::to_vec_pretty(&serde_json::json!({
                        "passed": true, "reason": reason, "app_cleared": true,
                        "preview_cleared": true, "pointer_pressed": update.pointer_pressed,
                    }))?,
                )?;
                return Ok::<_, anyhow::Error>(());
            }
            if !ready
                && update.source_dpi == 192
                && update
                    .app
                    .as_ref()
                    .is_some_and(|app| app.info.dpi == 192 && !app.bgra.is_empty())
            {
                ready = true;
                std::fs::write(out.join("ready.json"), b"{\"native_dpi\":192}")?;
            }
        }
    })
    .await
    .context("session loss observation deadline")?;
    connection.close(0_u8.into(), b"loss probe complete");
    endpoint.wait_idle().await;
    result
}
