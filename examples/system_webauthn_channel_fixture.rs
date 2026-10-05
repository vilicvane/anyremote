//! Synthetic capability responder for validating WTS file-handle semantics.
//! Authentication is always rejected. This is not the Host authenticator.
use anyhow::{Result, ensure};
use anyremote_virtual_channel::{Pipe, Stop, session_id};
use clap::Parser;
use serde_json::json;
use std::{
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 90)]
    seconds: u32,
}
fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "VM-only fixture"
    );
    let args = Args::parse();
    let log = Arc::new(Mutex::new(std::fs::File::create(args.out)?));
    let stop = Stop::new()?;
    let deadline = stop.clone();
    let watcher = thread::spawn(move || {
        if !deadline.wait(args.seconds.min(120) * 1000) {
            deadline.signal();
        }
    });
    let session = session_id()?;
    let mut next = Pipe::create(session, true, stop.clone())?;
    writeln!(
        log.lock().unwrap(),
        "{}",
        json!({"ready":true,"session":session,"synthetic_capabilities":true})
    )?;
    let mut jobs = vec![];
    for _ in 0..16 {
        if next.accept().is_err() {
            break;
        }
        let channel = next;
        next = Pipe::create(session, false, stop.clone())?;
        let log = log.clone();
        jobs.push(thread::spawn(move || {
            while let Ok(message) = channel.read_message() {
                let value: Result<ciborium::Value, _> = ciborium::from_reader(&message[..]);
                let command = value
                    .as_ref()
                    .ok()
                    .and_then(|v| v.as_map())
                    .and_then(|m| m.iter().find(|(k, _)| k.as_text() == Some("command")))
                    .and_then(|(_, v)| v.as_integer())
                    .map(i128::from);
                let _ = writeln!(
                    log.lock().unwrap(),
                    "{}",
                    json!({"bytes":message.len(),"command":command})
                );
                let mut response = if matches!(command, Some(6 | 8)) {
                    0u32
                } else {
                    0x80004001u32
                }
                .to_le_bytes()
                .to_vec();
                if command == Some(6) {
                    response.extend_from_slice(&1u32.to_le_bytes());
                }
                if command == Some(8) {
                    response.extend_from_slice(&9u32.to_le_bytes());
                }
                let mut pdu = (response.len() as u32).to_le_bytes().to_vec();
                pdu.extend_from_slice(&3u32.to_le_bytes());
                pdu.extend_from_slice(&response);
                if channel.write_message(&pdu).is_err() {
                    break;
                }
            }
        }));
    }
    stop.signal();
    for job in jobs {
        let _ = job.join();
    }
    let _ = watcher.join();
    Ok(())
}
