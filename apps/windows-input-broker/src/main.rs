//! Local High input owner; no network listener or arbitrary execution interface.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod actor;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "bootstrap.rs"]
mod broker_bootstrap;
#[cfg(windows)]
// Shared private source also exposes the opposite endpoint's operations.
#[allow(dead_code)]
#[path = "peer.rs"]
mod broker_peer;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "protocol.rs"]
mod broker_protocol;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "transport.rs"]
mod broker_transport;
#[cfg(windows)]
mod startup;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    let mut log = None;
    match startup::run(&mut log) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "Error: {error:#}");
            if let Some(log) = &mut log {
                let _ = writeln!(log, "Error: {error:#}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("anyremote-windows-input-broker requires Windows 11");
}
