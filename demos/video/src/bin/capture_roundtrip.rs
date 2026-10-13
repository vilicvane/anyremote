//! VM-only native input, capture, encode/decode and displayed-pixel acceptance.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    let args = anyremote_video_demo::Arguments::parse()?;
    args.report(&anyremote_video_demo::fixture::run(&args)?)
}

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_roundtrip requires the ANYREMOTE-LAB Windows VM");
}
