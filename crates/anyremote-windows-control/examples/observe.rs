//! Observe one explicitly selected window without injecting input or capturing pixels.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_control::{Error, WindowTracker};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HWND;

    let mut args = std::env::args().skip(1);
    let hwnd = args
        .next()
        .ok_or("usage: observe DECIMAL_HWND [SECONDS]")?
        .parse::<usize>()?;
    let seconds = args
        .next()
        .map(|value| value.parse::<u64>())
        .transpose()?
        .unwrap_or(30);
    if args.next().is_some() || hwnd == 0 || seconds == 0 {
        return Err("usage: observe DECIMAL_HWND [SECONDS>0]".into());
    }
    let tracker = WindowTracker::new()?;
    let window = tracker.track(HWND(hwnd as *mut _))?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or("observation duration is too large")?;
    let mut printed = None;
    loop {
        let revision = tracker.revision();
        let snapshot = match window.snapshot() {
            Ok(snapshot) => snapshot,
            Err(Error::StateChanged) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tracker.wait_for_change(revision, Some(remaining))?;
                continue;
            }
            Err(error) => {
                eprintln!("Window observation stopped: {error}");
                break;
            }
        };
        if printed != Some(snapshot.revision) {
            println!(
                "id={} hwnd={hwnd} pid={} thread={} owner={:?} window={:?} client={:?} dpi={} visible={} enabled={} minimized={} maximized={} foreground={} revision={} position={} layout={} input={}",
                snapshot.id.value(),
                snapshot.pid,
                snapshot.thread_id,
                snapshot.owner,
                snapshot.window,
                snapshot.client,
                snapshot.dpi,
                snapshot.visible,
                snapshot.enabled,
                snapshot.minimized,
                snapshot.maximized,
                snapshot.foreground,
                snapshot.revision,
                snapshot.position_revision,
                snapshot.layout_revision,
                snapshot.input_revision,
            );
            printed = Some(snapshot.revision);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tracker.wait_for_change(revision, Some(remaining))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
