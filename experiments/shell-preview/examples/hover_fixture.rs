//! VM-only UI fixture: replay a captured native panel without moving the same
//! desktop's source pointer. This verifies local hover/click lifecycle only.
#![windows_subsystem = "windows"]

use anyhow::{Context, Result, ensure};
use anyremote_shell_preview_lab::{Command, Surface, Update, client};
use std::{io::Write, path::PathBuf, sync::Arc};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(error) = run().await {
        let _ = std::fs::write(
            std::env::temp_dir().join("hover-fixture-error.txt"),
            format!("{error:#}"),
        );
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").unwrap_or_default() == "ANYREMOTE-LAB",
        "UI fixture is VM-only"
    );
    let mut args = std::env::args_os().skip(1);
    let image = PathBuf::from(args.next().context("BMP path required")?);
    let log = PathBuf::from(args.next().context("log path required")?);
    let bytes = std::fs::read(image)?;
    ensure!(bytes.len() >= 54 && &bytes[..2] == b"BM", "expected BMP");
    let u32_at = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let width = u32_at(18);
    let height = -(u32_at(22) as i32);
    ensure!(
        height > 0 && width > 0 && width <= 8192 && height <= 4096,
        "expected bounded top-down BMP"
    );
    ensure!(
        u32_at(10) == 54
            && u32_at(14) == 40
            && bytes[28..30] == 32u16.to_le_bytes()
            && u32_at(30) == 0,
        "expected uncompressed BGRA BMP"
    );
    let height = height as u32;
    ensure!(
        bytes.len() == 54 + width as usize * height as usize * 4,
        "unexpected BMP length"
    );
    let pixels = bytes[54..].to_vec();
    let mut log = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(log)?;
    let (commands, mut incoming) = tokio::sync::mpsc::channel::<Command>(64);
    let (publish, updates) = tokio::sync::watch::channel(Arc::new(Update::status(
        "Local hover fixture; no remote input",
    )));
    let mut workers = tokio::task::JoinSet::new();
    workers.spawn(async move {
        let mut update = Update::default();
        let mut generation = 0;
        while let Some(command) = incoming.recv().await {
            writeln!(log, "{}", serde_json::to_string(&command)?)?;
            log.flush()?;
            match command {
                Command::Open => {
                    generation += 1;
                    update = Update {
                        surface: Some(Surface {
                            generation,
                            hwnd: 1,
                            rect: [0, 0, width as i32, height as i32],
                            class_name: "RecordedShellPixels".into(),
                            capture_mode: "ui-fixture".into(),
                        }),
                        width,
                        height,
                        bgra: pixels.clone(),
                        capture_timestamp_100ns: generation as i64,
                        message: "Local UI fixture".into(),
                        ..Default::default()
                    };
                }
                Command::Blur => update = Update::status("Fixture preview closed"),
                Command::Button { down, .. } => update.pointer_pressed = down,
                Command::Move { .. }
                | Command::Configure { .. }
                | Command::WindowFocus { .. }
                | Command::WindowPointer { .. } => continue,
            }
            update.sequence += 1;
            publish.send_replace(Arc::new(update.clone()));
        }
        Ok::<_, anyhow::Error>(())
    });
    client::run(commands, updates)
}
