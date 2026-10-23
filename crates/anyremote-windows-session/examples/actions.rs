//! Explicit native requests for an intentionally selected test session.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_session::{LaunchOptions, Session};
    let mut args = std::env::args_os().skip(1);
    let id = args
        .next()
        .ok_or("usage: actions SESSION_ID lock|connect-console|disconnect|launch [EXE ARGS...]")?;
    let id: u32 = id.to_str().ok_or("session ID must be numeric")?.parse()?;
    let action = args.next().ok_or("missing action")?;
    let session = Session::open(id)?;
    match action.to_str() {
        Some("lock") => session.lock()?,
        Some("connect-console") => session.connect_console()?,
        Some("disconnect") => session.disconnect()?,
        Some("launch") => {
            let mut options = LaunchOptions::new(args.next().ok_or("missing absolute executable")?);
            options.args = args.collect();
            let process = session.launch(&options)?;
            println!("{}", serde_json::to_string(process.identity())?);
            return Ok(());
        }
        _ => return Err("unknown action".into()),
    }
    eprintln!("Request accepted; the following query is observation, not a restoration guarantee.");
    println!("{}", serde_json::to_string(&session.read()?)?);
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
