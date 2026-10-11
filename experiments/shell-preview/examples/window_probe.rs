//! Network-only lab diagnostic. Usage: window_probe CONNECT CERT TOKEN_FILE OUT_DIR
//! [--focus-only | --click X Y]. Click coordinates are current physical APP pixels.
//! Each ten-second deadline bounds a diagnostic operation, not product rendering.
use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use anyremote_shell_preview_lab::{AppView, Command, Update, transport};
use quinn::SendStream;
use serde_json::json;
use tokio::sync::watch;

const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
struct Received {
    frame: Option<Arc<Update>>,
    error: Option<String>,
}

fn valid_app(app: &AppView) -> bool {
    let width = i64::from(app.info.rect[2]) - i64::from(app.info.rect[0]);
    let height = i64::from(app.info.rect[3]) - i64::from(app.info.rect[1]);
    !app.info.closed
        && !app.info.minimized
        && app.width > 0
        && app.height > 0
        && i64::from(app.width) == width
        && i64::from(app.height) == height
        && u64::from(app.width) * u64::from(app.height) * 4 == app.bgra.len() as u64
}

fn save_bmp(path: &Path, app: &AppView) -> Result<()> {
    ensure!(valid_app(app), "cannot save an invalid app frame");
    let length = u32::try_from(app.bgra.len())?;
    let width = i32::try_from(app.width)?;
    let height = i32::try_from(app.height)?;
    let mut bytes = Vec::with_capacity(54 + app.bgra.len());
    bytes.extend_from_slice(b"BM");
    bytes.extend_from_slice(
        &length
            .checked_add(54)
            .context("BMP size overflow")?
            .to_le_bytes(),
    );
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&54_u32.to_le_bytes());
    bytes.extend_from_slice(&40_u32.to_le_bytes());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&(-height).to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&32_u16.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&[0; 16]);
    bytes.extend_from_slice(&app.bgra);
    std::fs::write(path, bytes)?;
    Ok(())
}

fn save_step(
    out: &Path,
    name: &str,
    command: Option<&Command>,
    observed: &Received,
    error: Option<&str>,
) -> Result<()> {
    let frame = observed.frame.as_deref();
    let app = frame.and_then(|frame| frame.app.as_ref());
    let value = json!({
        "step": name,
        "command": command,
        "passed": error.is_none(),
        "error": error,
        "receive_error": observed.error,
        "sequence": frame.map(|frame| frame.sequence),
        "source_dpi": frame.map(|frame| frame.source_dpi),
        "foreground": frame.map(|frame| frame.foreground),
        "message": frame.map(|frame| &frame.message),
        "app": app.map(|app| json!({
            "info": app.info,
            "width": app.width,
            "height": app.height,
            "capture_timestamp_100ns": app.capture_timestamp_100ns,
            "valid_frame": valid_app(app),
        })),
    });
    std::fs::write(
        out.join(format!("{name}.json")),
        serde_json::to_vec_pretty(&value)?,
    )?;
    if let Some(app) = app.filter(|app| valid_app(app)) {
        save_bmp(&out.join(format!("{name}.bmp")), app)?;
    }
    Ok(())
}

async fn wait_for(
    updates: &mut watch::Receiver<Received>,
    matches: impl Fn(&Update, &AppView) -> bool,
) -> Result<Arc<Update>> {
    loop {
        let observed = updates.borrow_and_update().clone();
        if let Some(error) = observed.error {
            bail!("receiving source updates: {error}");
        }
        if let Some(frame) = observed.frame
            && frame
                .app
                .as_ref()
                .is_some_and(|app| valid_app(app) && matches(&frame, app))
        {
            return Ok(frame);
        }
        updates
            .changed()
            .await
            .context("source update reader stopped")?;
    }
}

async fn operation(
    send: &mut SendStream,
    updates: &mut watch::Receiver<Received>,
    out: &Path,
    name: &str,
    command: Option<Command>,
    matches: impl Fn(&Update, &AppView) -> bool,
) -> Result<Arc<Update>> {
    let result = tokio::time::timeout(DEADLINE, async {
        if let Some(command) = &command {
            transport::send_command(send, command).await?;
        }
        wait_for(updates, matches).await
    })
    .await
    .with_context(|| format!("{name}: diagnostic deadline exceeded (10 seconds)"))
    .and_then(|result| result);
    let observed = match &result {
        Ok(frame) => Received {
            frame: Some(frame.clone()),
            error: None,
        },
        Err(_) => updates.borrow().clone(),
    };
    let error = result.as_ref().err().map(|error| format!("{error:#}"));
    save_step(out, name, command.as_ref(), &observed, error.as_deref())?;
    println!(
        "{name}: {}",
        if result.is_ok() { "passed" } else { "failed" }
    );
    result
}

async fn dpi(
    send: &mut SendStream,
    updates: &mut watch::Receiver<Received>,
    out: &Path,
    name: &str,
    requested: u32,
) -> Result<Arc<Update>> {
    operation(
        send,
        updates,
        out,
        name,
        Some(Command::Configure { dpi: requested }),
        |frame, app| frame.source_dpi == requested && app.info.dpi == requested,
    )
    .await
}

async fn focus(
    send: &mut SendStream,
    updates: &mut watch::Receiver<Received>,
    out: &Path,
    name: &str,
    active: bool,
    request: u64,
) -> Result<Arc<Update>> {
    operation(
        send,
        updates,
        out,
        name,
        Some(Command::WindowFocus { active, request }),
        |_, app| app.info.focus_ack >= request && app.info.active == active,
    )
    .await
}

async fn app_click(
    send: &mut SendStream,
    updates: &mut watch::Receiver<Received>,
    out: &Path,
    active: &Update,
    x: i32,
    y: i32,
) -> Result<()> {
    let app = active.app.as_ref().context("active APP frame missing")?;
    ensure!(
        valid_app(app) && app.info.active,
        "APP is not active and ready"
    );
    ensure!(
        x >= 0 && y >= 0 && x < app.width as i32 && y < app.height as i32,
        "click point ({x}, {y}) is outside {}x{} APP pixels",
        app.width,
        app.height
    );
    let generation = app.info.generation;
    let timestamp = app.capture_timestamp_100ns;
    let commands = [true, false].map(|down| Command::WindowPointer {
        generation,
        x,
        y,
        down: Some(down),
    });
    std::fs::write(
        out.join("10-app-click-input.json"),
        serde_json::to_vec_pretty(&json!({
            "commands": commands,
            "before_sequence": active.sequence,
            "before_capture_timestamp_100ns": timestamp,
            "before_info": app.info,
            "observation": "A newer valid frame is not proof that the APP executed the click. Check the source fixture action log separately.",
        }))?,
    )?;
    let result = tokio::time::timeout(DEADLINE, async {
        for command in &commands {
            transport::send_command(send, command).await?;
        }
        wait_for(updates, |frame, app| {
            frame.sequence > active.sequence && app.capture_timestamp_100ns > timestamp
        })
        .await
    })
    .await
    .context("10-app-click: diagnostic deadline exceeded (10 seconds)")
    .and_then(|result| result);
    let observed = match &result {
        Ok(frame) => Received {
            frame: Some(frame.clone()),
            error: None,
        },
        Err(_) => updates.borrow().clone(),
    };
    let error = result.as_ref().err().map(|error| format!("{error:#}"));
    save_step(
        out,
        "10-app-click",
        Some(&commands[1]),
        &observed,
        error.as_deref(),
    )?;
    // The caller's existing restore-focus operation releases any held button
    // even when the second send or the frame observation fails.
    result?;
    println!("10-app-click: newer frame received; verify the source action log");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 4
            || (args.len() == 5 && args[4] == "--focus-only")
            || (args.len() == 7 && args[4] == "--click"),
        "usage: window_probe CONNECT CERT TOKEN_FILE OUT_DIR [--focus-only | --click X Y]"
    );
    let click = if args.len() == 7 {
        Some((
            args[5]
                .to_str()
                .context("X must be UTF-8")?
                .parse::<i32>()?,
            args[6]
                .to_str()
                .context("Y must be UTF-8")?
                .parse::<i32>()?,
        ))
    } else {
        None
    };
    let address: SocketAddr = args[0].to_str().context("CONNECT must be UTF-8")?.parse()?;
    let cert = Path::new(&args[1]);
    let token = std::fs::read_to_string(&args[2]).context("read token file")?;
    let out = Path::new(&args[3]);
    std::fs::create_dir_all(out)?;
    let (endpoint, connection) = tokio::time::timeout(DEADLINE, transport::connect(address, cert))
        .await
        .context("connect diagnostic deadline exceeded")??;
    let (mut send, mut recv) =
        tokio::time::timeout(DEADLINE, transport::open(&connection, token.trim()))
            .await
            .context("control lease diagnostic deadline exceeded")??;

    // Never cancel read_update at a step deadline: it may be between blocks.
    // A single reader preserves stream framing while each operation times out
    // only its wait for state, allowing restoration to use the same connection.
    let (publish, mut updates) = watch::channel(Received::default());
    let reader = tokio::spawn(async move {
        let mut latest = None;
        loop {
            match transport::read_update(&mut recv).await {
                Ok(frame) => {
                    latest = Some(Arc::new(frame));
                    publish.send_replace(Received {
                        frame: latest.clone(),
                        error: None,
                    });
                }
                Err(error) => {
                    publish.send_replace(Received {
                        frame: latest,
                        error: Some(format!("{error:#}")),
                    });
                    break;
                }
            }
        }
    });

    let mut original = None;
    let test = async {
        let initial = operation(&mut send, &mut updates, out, "00-initial", None, |_, _| {
            true
        })
        .await?;
        let info = initial
            .app
            .as_ref()
            .context("initial app missing")?
            .info
            .clone();
        let request = info
            .focus_ack
            .checked_add(1)
            .context("focus sequence exhausted")?;
        ensure!(
            (96..=480).contains(&info.dpi),
            "initial DPI cannot be restored by this source"
        );
        original = Some(info);
        for (index, requested) in [96, 192, 144, 192]
            .into_iter()
            .enumerate()
            .filter(|_| args.len() == 4)
        {
            dpi(
                &mut send,
                &mut updates,
                out,
                &format!("{:02}-dpi-{requested}", index + 1),
                requested,
            )
            .await?;
        }
        focus(
            &mut send,
            &mut updates,
            out,
            "05-focus-inactive",
            false,
            request,
        )
        .await?;
        let active = focus(
            &mut send,
            &mut updates,
            out,
            "06-focus-active",
            true,
            request + 1,
        )
        .await?;
        if let Some((x, y)) = click {
            app_click(&mut send, &mut updates, out, &active, x, y).await?;
        }
        focus(
            &mut send,
            &mut updates,
            out,
            "07-focus-inactive",
            false,
            request + 2,
        )
        .await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    let mut restoration_errors = Vec::new();
    if let Some(info) = original {
        if let Err(error) = dpi(&mut send, &mut updates, out, "08-restore-dpi", info.dpi).await {
            restoration_errors.push(format!("restore DPI: {error:#}"));
        }
        // Try focus independently even when the DPI restoration failed.
        if let Err(error) = focus(
            &mut send,
            &mut updates,
            out,
            "09-restore-focus",
            info.active,
            info.focus_ack + 4,
        )
        .await
        {
            restoration_errors.push(format!("restore focus: {error:#}"));
        }
    }
    connection.close(0_u8.into(), b"window probe complete");
    reader.abort();
    let _ = reader.await;
    let _ = tokio::time::timeout(DEADLINE, endpoint.wait_idle()).await;

    let test_error = test.err().map(|error| format!("{error:#}"));
    let passed = test_error.is_none() && restoration_errors.is_empty();
    std::fs::write(
        out.join("result.json"),
        serde_json::to_vec_pretty(&json!({
            "passed": passed,
            "click": click.map(|(x, y)| json!({"x":x,"y":y,"source_action_verified":false})),
            "test_error": test_error,
            "restoration_errors": restoration_errors,
        }))?,
    )?;
    ensure!(
        passed,
        "window probe failed; inspect {}",
        out.join("result.json").display()
    );
    println!("All requested observations passed and initial state restored.");
    Ok(())
}
