//! Explicit deployment tool for the AnyRemote remote text service.

#[cfg(windows)]
mod registration;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    registration::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("AnyRemote Windows text service requires Windows");
}
