//! VM-only UI fixture: replay a captured native panel without moving the same
//! desktop's source pointer. This verifies local hover/click lifecycle only.
#![windows_subsystem = "windows"]

use anyhow::{Context, Result, ensure};
use anyremote_shell_preview_lab::{AppView, Command, Surface, Update, WindowInfo, client};
use std::{io::Write, path::PathBuf, sync::Arc};

const APP_PIXEL: [u8; 4] = [180, 180, 180, 255];
const TRANSITION_PIXEL: [u8; 4] = [32, 128, 224, 255];

#[derive(Default)]
struct PreviewFocus {
    activation_sent: bool,
    transition_sent: bool,
}

impl PreviewFocus {
    fn edge(&mut self, app: &mut AppView, down: bool) -> Option<&'static str> {
        let phase = if down && !self.activation_sent {
            self.activation_sent = true;
            if !app.info.active {
                app.info.focus_revision += 1;
            }
            app.info.active = true;
            return Some("focus_on_press");
        } else if down && !self.transition_sent && app.info.active {
            self.transition_sent = true;
            app.info.active = false;
            app.info.focus_transition = true;
            "focus_transition_on_press"
        } else if !down && app.info.focus_transition {
            app.info.active = true;
            app.info.focus_transition = false;
            "focus_transition_on_release"
        } else {
            return None;
        };
        app.info.focus_revision += 1;
        let color = if app.info.focus_transition {
            TRANSITION_PIXEL
        } else {
            APP_PIXEL
        };
        for pixel in app.bgra.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&color);
        }
        // The client must receive a genuinely new image, so the harness can
        // observe its pixels before checking that native focus stayed put.
        app.capture_timestamp_100ns += 1;
        Some(phase)
    }
}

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
    let focus_on_click = args.next().is_some_and(|value| value == "--focus-on-click");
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
    let mut initial = Update::status("Local hover fixture; no remote input");
    if focus_on_click {
        initial.app = Some(AppView {
            info: WindowInfo {
                hwnd: 1,
                pid: 1,
                title: "Simulated APP focus during preview click".into(),
                rect: [0, 0, 240, 120],
                dpi: 96,
                requested_dpi: 96,
                generation: 1,
                ..Default::default()
            },
            width: 240,
            height: 120,
            bgra: APP_PIXEL.repeat(240 * 120),
            ..Default::default()
        });
    }
    let (publish, updates) = tokio::sync::watch::channel(Arc::new(initial.clone()));
    let mut workers = tokio::task::JoinSet::new();
    workers.spawn(async move {
        let mut update = initial;
        let mut generation = 0;
        let mut preview_focus = PreviewFocus::default();
        while let Some(command) = incoming.recv().await {
            writeln!(log, "{}", serde_json::to_string(&command)?)?;
            log.flush()?;
            match command {
                Command::Open => {
                    generation += 1;
                    update = Update {
                        app: update.app.clone(),
                        input_ack: update.input_ack,
                        source_dpi: 96,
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
                Command::Blur => {
                    update = Update {
                        app: update.app.clone(),
                        input_ack: update.input_ack,
                        ..Update::status("Fixture preview closed")
                    };
                }
                Command::Button { down, .. } => {
                    update.pointer_pressed = down;
                    if focus_on_click
                        && let Some(app) = update.app.as_mut()
                        && let Some(phase) = preview_focus.edge(app, down)
                    {
                        writeln!(
                            log,
                            "{}",
                            serde_json::json!({
                                (phase): true,
                                "active": app.info.active,
                                "focus_transition": app.info.focus_transition,
                                "focus_revision": app.info.focus_revision,
                                "capture_timestamp_100ns": app.capture_timestamp_100ns,
                            })
                        )?;
                        log.flush()?;
                    }
                }
                Command::WindowFocus { active, request } => {
                    let Some(app) = &mut update.app else { continue };
                    if app.info.active != active {
                        app.info.focus_revision += 1;
                    }
                    app.info.active = active;
                    app.info.focus_transition = false;
                    app.info.focus_ack = request;
                    app.info.focus_ack_revision = app.info.focus_revision;
                }
                Command::Configure { dpi } => {
                    let Some(app) = &mut update.app else { continue };
                    app.info.dpi = dpi;
                    app.info.requested_dpi = dpi;
                }
                Command::Barrier { request } => {
                    anyhow::ensure!(request > update.input_ack, "stale input barrier");
                    update.input_ack = request;
                }
                Command::Move { .. } | Command::WindowPointer { .. } => continue,
            }
            update.sequence += 1;
            publish.send_replace(Arc::new(update.clone()));
        }
        Ok::<_, anyhow::Error>(())
    });
    client::run(commands, updates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_handoff_changes_raw_focus_and_pixels_without_acknowledging_intent() {
        let mut app = AppView {
            info: WindowInfo {
                focus_ack: 4,
                focus_ack_revision: 7,
                focus_revision: 7,
                ..Default::default()
            },
            bgra: APP_PIXEL.repeat(2),
            ..Default::default()
        };
        let mut scenario = PreviewFocus::default();
        assert_eq!(scenario.edge(&mut app, true), Some("focus_on_press"));
        assert!(app.info.active && !app.info.focus_transition);
        assert_eq!(app.info.focus_revision, 8);
        assert_eq!(scenario.edge(&mut app, false), None);

        assert_eq!(
            scenario.edge(&mut app, true),
            Some("focus_transition_on_press")
        );
        assert!(!app.info.active && app.info.focus_transition);
        assert_eq!(app.info.focus_revision, 9);
        assert_eq!(app.capture_timestamp_100ns, 1);
        assert_eq!(app.bgra, TRANSITION_PIXEL.repeat(2));

        assert_eq!(
            scenario.edge(&mut app, false),
            Some("focus_transition_on_release")
        );
        assert!(app.info.active && !app.info.focus_transition);
        assert_eq!(app.info.focus_revision, 10);
        assert_eq!(app.capture_timestamp_100ns, 2);
        assert_eq!(app.bgra, APP_PIXEL.repeat(2));
        assert_eq!((app.info.focus_ack, app.info.focus_ack_revision), (4, 7));
        assert_eq!(scenario.edge(&mut app, true), None);
        assert_eq!(scenario.edge(&mut app, false), None);
    }
}
