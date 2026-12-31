//! Explicit deployment tool for the AnyRemote remote text service.

#[cfg(windows)]
mod hook_bridge;
#[cfg(windows)]
mod registration;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("hook-bridge") {
        args.next();
        return hook_bridge::run(args);
    }
    registration::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("AnyRemote Windows text service requires Windows");
}
