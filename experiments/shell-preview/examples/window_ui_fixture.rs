//! VM-only client UI fixture. Usage: window_ui_fixture BMP LOG EVENT_PREFIX
//! The simulated APP sends pixels and focus state; it never operates a source APP.
//! Signal EVENT_PREFIX.merge-next-blur to merge the next blur acknowledgement
//! and a subsequent simulated native activation into a single published update.
#![windows_subsystem = "windows"]

use std::{io::Write, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, ensure};
use anyremote_shell_preview_lab::{AppView, Command, Update, WindowInfo, client};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
    core::HSTRING,
};

struct Events([HANDLE; 5]);

impl Events {
    fn new(prefix: &str) -> Result<Self> {
        let mut events = Self([HANDLE::default(); 5]);
        for (index, name) in ["active", "inactive", "barrier", "stop", "merge-next-blur"]
            .iter()
            .enumerate()
        {
            events.0[index] = unsafe {
                CreateEventW(
                    None,
                    false,
                    false,
                    &HSTRING::from(format!("{prefix}.{name}")),
                )?
            };
        }
        Ok(events)
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        for handle in self.0 {
            if !handle.is_invalid() {
                let _ = unsafe { CloseHandle(handle) };
            }
        }
    }
}

enum Remote {
    Focus(bool),
    Barrier,
    Stop,
    MergeNextBlur,
}

fn bitmap(path: PathBuf) -> Result<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path)?;
    ensure!(bytes.len() >= 54 && &bytes[..2] == b"BM", "expected BMP");
    let value = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let width = value(18);
    let signed_height = value(22) as i32;
    ensure!(
        width > 0 && width <= 8192 && (-4096..=-1).contains(&signed_height),
        "expected bounded top-down BMP"
    );
    ensure!(
        value(10) == 54
            && value(14) == 40
            && bytes[26..28] == 1_u16.to_le_bytes()
            && bytes[28..30] == 32_u16.to_le_bytes()
            && value(30) == 0,
        "expected uncompressed BGRA BMP"
    );
    let height = (-signed_height) as u32;
    ensure!(
        bytes.len() == 54 + width as usize * height as usize * 4,
        "unexpected BMP length"
    );
    Ok((width, height, bytes[54..].to_vec()))
}

fn record(log: &mut impl Write, row: serde_json::Value) -> Result<()> {
    writeln!(log, "{row}")?;
    log.flush()?;
    Ok(())
}

fn publish_state(
    log: &mut impl Write,
    publish: &watch::Sender<Arc<Update>>,
    update: &mut Update,
    cause: &str,
) -> Result<()> {
    update.sequence += 1;
    record(
        log,
        json!({
            "kind": "state", "cause": cause, "sequence": update.sequence,
            "source_dpi": update.source_dpi, "info": update.app.as_ref().unwrap().info,
        }),
    )?;
    publish.send_replace(Arc::new(update.clone()));
    Ok(())
}

fn command(
    log: &mut impl Write,
    publish: &watch::Sender<Arc<Update>>,
    update: &mut Update,
    input: Command,
    merge_next_blur: &mut bool,
) -> Result<()> {
    record(log, json!({"kind":"command", "command":input}))?;
    let info = &mut update.app.as_mut().unwrap().info;
    let mut cause = "command";
    match input {
        Command::Configure { dpi } => {
            info.requested_dpi = dpi;
            info.dpi = dpi;
            update.source_dpi = dpi;
        }
        Command::WindowFocus { active, request } => {
            if request <= info.focus_ack && request != 0 {
                record(log, json!({"kind":"old_focus_ignored","request":request}))?;
                return Ok(());
            }
            info.focus_ack = request;
            if info.active != active {
                info.active = active;
                info.focus_revision += 1;
            }
            info.focus_ack_revision = info.focus_revision;
            if !active && std::mem::take(merge_next_blur) {
                info.active = true;
                info.focus_revision += 1;
                cause = "merged-focus";
            }
        }
        Command::Blur => update.pointer_pressed = false,
        Command::Barrier { request } => {
            anyhow::ensure!(request > update.input_ack, "stale input barrier");
            update.input_ack = request;
        }
        Command::WindowPointer { .. }
        | Command::Open
        | Command::Move { .. }
        | Command::Button { .. } => return Ok(()),
    }
    publish_state(log, publish, update, cause)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(error) = run().await {
        let _ = std::fs::write(
            std::env::temp_dir().join("window-ui-fixture-error.txt"),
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
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        args.len() == 3,
        "usage: window_ui_fixture BMP LOG EVENT_PREFIX"
    );
    let prefix = args[2].to_str().context("event prefix must be UTF-8")?;
    let suffix = prefix
        .strip_prefix("Local\\AnyRemote.WindowFocus.")
        .context("unexpected event namespace")?;
    ensure!(
        suffix.len() == 32 && suffix.bytes().all(|c| c.is_ascii_hexdigit()),
        "expected unique event suffix"
    );
    let (width, height, pixels) = bitmap(PathBuf::from(&args[0]))?;
    let events = Events::new(prefix)?;
    let mut log = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&args[1])?;
    record(
        &mut log,
        json!({
            "kind":"ready", "pid":std::process::id(), "event_prefix":prefix,
            "simulated":true, "width":width, "height":height,
        }),
    )?;
    let update = Update {
        app: Some(AppView {
            info: WindowInfo {
                hwnd: 1,
                pid: std::process::id(),
                title: "Window focus UI fixture".into(),
                rect: [0, 0, width as i32, height as i32],
                dpi: 96,
                requested_dpi: 96,
                generation: 1,
                ..Default::default()
            },
            width,
            height,
            bgra: pixels,
            capture_timestamp_100ns: 1,
        }),
        source_dpi: 96,
        message: "Simulated source; client focus acceptance only".into(),
        ..Default::default()
    };
    let (commands, mut incoming) = mpsc::channel::<Command>(64);
    let (publish, updates) = watch::channel(Arc::new(update.clone()));
    let (remote, mut requests) = mpsc::channel::<Remote>(4);
    let handles = events.0.map(|h| h.0 as usize);
    let event_reader = std::thread::spawn(move || -> Result<()> {
        let handles = handles.map(|h| HANDLE(h as *mut _));
        loop {
            let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            let index = result.0.wrapping_sub(WAIT_OBJECT_0.0);
            let request = match index {
                0 => Remote::Focus(true),
                1 => Remote::Focus(false),
                2 => Remote::Barrier,
                3 => Remote::Stop,
                4 => Remote::MergeNextBlur,
                _ => anyhow::bail!("named-event wait failed: {}", result.0),
            };
            if remote.blocking_send(request).is_err() || index == 3 {
                return Ok(());
            }
        }
    });
    let actor = tokio::spawn(async move {
        let mut update = update;
        let mut barrier = 0_u64;
        let mut merge_next_blur = false;
        loop {
            tokio::select! {
                input = incoming.recv() => {
                    let Some(input) = input else { break };
                    command(&mut log, &publish, &mut update, input, &mut merge_next_blur)?;
                }
                request = requests.recv() => {
                    let Some(request) = request else { break };
                    // Consume prior client intentions before an external change.
                    while let Ok(input) = incoming.try_recv() {
                        command(&mut log, &publish, &mut update, input, &mut merge_next_blur)?;
                    }
                    match request {
                        Remote::Focus(active) => {
                            let info = &mut update.app.as_mut().unwrap().info;
                            if info.active != active {
                                info.active = active;
                                info.focus_revision += 1;
                            }
                            publish_state(&mut log, &publish, &mut update, "remote")?;
                        }
                        Remote::Barrier => {
                            barrier += 1;
                            record(&mut log, json!({"kind":"barrier","id":barrier}))?;
                        }
                        Remote::Stop => break,
                        Remote::MergeNextBlur => {
                            merge_next_blur = true;
                            record(&mut log, json!({"kind":"merge_armed"}))?;
                        }
                    }
                }
            }
        }
        record(&mut log, json!({"kind":"stopped"}))?;
        Ok::<(), anyhow::Error>(())
    });
    let result = client::run(commands, updates);
    unsafe { SetEvent(events.0[3])? };
    event_reader
        .join()
        .map_err(|_| anyhow::anyhow!("event reader panicked"))??;
    actor.await??;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_publishes_ack_and_later_activation_in_one_snapshot() {
        let mut update = Update {
            app: Some(AppView {
                info: WindowInfo {
                    active: true,
                    focus_ack: 4,
                    focus_ack_revision: 10,
                    focus_revision: 10,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let (publish, observed) = watch::channel(Arc::new(update.clone()));
        let mut log = Vec::new();
        let mut merge_next_blur = true;
        command(
            &mut log,
            &publish,
            &mut update,
            Command::WindowFocus {
                active: false,
                request: 5,
            },
            &mut merge_next_blur,
        )
        .unwrap();
        let snapshot = observed.borrow();
        let info = &snapshot.app.as_ref().unwrap().info;
        assert!(info.active);
        assert_eq!(info.focus_ack, 5);
        assert_eq!(info.focus_ack_revision, 11);
        assert_eq!(info.focus_revision, 12);
        assert_eq!(snapshot.sequence, 1);
        assert!(!merge_next_blur);
        let rows: Vec<serde_json::Value> = String::from_utf8(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["kind"], "command");
        assert_eq!(rows[1]["kind"], "state");
        assert_eq!(rows[1]["cause"], "merged-focus");
    }
}
