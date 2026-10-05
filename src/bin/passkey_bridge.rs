//! Browser native-messaging host. No credentials, session tokens or requests
//! are persisted. Its local pipe exists only while a remote client is attached.
#[path = "../audio_capture.rs"]
mod audio_capture;
#[path = "../passkey.rs"]
mod passkey;
#[path = "../passkey_pipe.rs"]
mod passkey_pipe;
use anyhow::{Result, ensure};
use std::{io, sync::Arc};
fn main() -> Result<()> {
    let origin = std::env::args().nth(1).unwrap_or_default();
    ensure!(
        origin == include_str!("../../extensions/passkey/origin.txt").trim(),
        "Unexpected native-messaging origin"
    );
    let mut pipe = passkey_pipe::Pipe::open(Arc::new(audio_capture::Event::manual()?))?;
    let mut out = pipe.clone();
    // stdin is owned by the browser. Browser exit closes it. Pipe closure exits
    // the process rather than waiting forever for a service-worker stdin.
    std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut input = io::stdin().lock();
            loop {
                let request: passkey::Request = passkey::read(&mut input)?;
                passkey::write(&mut out, &request)?;
            }
        })();
        let _ = result;
        std::process::exit(0);
    });
    let mut stdout = io::stdout().lock();
    loop {
        let value: serde_json::Value = passkey::read(&mut pipe)?;
        passkey::write(&mut stdout, &value)?;
    }
}
