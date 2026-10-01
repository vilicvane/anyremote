#![windows_subsystem = "windows"]
//! Fixed harmless approval target: ignores all arguments, writes one token snapshot,
//! and exits. It has no process-launching, service, input or command-execution APIs.
#[path = "../session.rs"]
#[allow(dead_code)]
mod session;
use std::{
    fs::File,
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};
fn run() -> anyhow::Result<()> {
    let executable = std::env::current_exe()?;
    let path = executable
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no executable directory"))?
        .join("target-result.json");
    let mut file = File::options().write(true).create_new(true).open(path)?;
    file.write_all(&serde_json::to_vec_pretty(&serde_json::json!({"ran":true,"executable":executable,
        "unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),"environment":session::snapshot()}))?)?;
    file.flush()?;
    Ok(())
}
fn main() {
    if run().is_err() {
        std::process::exit(1);
    }
}
