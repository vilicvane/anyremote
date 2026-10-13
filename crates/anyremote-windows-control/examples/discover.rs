//! Enumerate desktop window facts, then refresh only after a notification.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_control::{Error, WindowTracker};
    use std::time::{Duration, Instant};

    let mut arguments = std::env::args().skip(1);
    let seconds = arguments
        .next()
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(30);
    if seconds == 0 || arguments.next().is_some() {
        return Err("usage: discover [SECONDS>0]".into());
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or("duration too large")?;
    let tracker = WindowTracker::new()?;
    loop {
        let revision = tracker.revision();
        match tracker.discover() {
            Ok(desktop) => {
                println!(
                    "desktop revision={} windows={} unavailable={}",
                    desktop.revision,
                    desktop.windows.len(),
                    desktop.unavailable.len()
                );
                for entry in desktop.windows {
                    println!(
                        "id={} hwnd={:?} owner={:?} root_owner={:?} pid={} tid={} visible={} enabled={} z={} style={:?} extended={:?} class={:?}",
                        entry.target.id().value(),
                        entry.target.hwnd(),
                        entry.snapshot.owner,
                        entry.root_owner,
                        entry.snapshot.pid,
                        entry.snapshot.thread_id,
                        entry.snapshot.visible,
                        entry.snapshot.enabled,
                        entry.z_order,
                        entry.style,
                        entry.extended_style,
                        entry.class_name
                    );
                }
                for entry in desktop.unavailable {
                    eprintln!("unavailable hwnd={:?}: {}", entry.hwnd, entry.error);
                }
            }
            Err(Error::StateChanged) => {}
            Err(error) => return Err(error.into()),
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
