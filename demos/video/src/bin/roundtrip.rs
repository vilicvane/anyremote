//! Synthetic GPU encode/decode acceptance, without desktop capture or input.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args = anyremote_video_demo::Arguments::parse()?;
    args.report(&anyremote_video_demo::synthetic::run(&args)?)
}

#[cfg(not(windows))]
fn main() {
    eprintln!("roundtrip requires Windows");
}
