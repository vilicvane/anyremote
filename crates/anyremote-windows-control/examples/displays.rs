//! Observe monitor identities using a native message loop, without capture/input.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_control::{DisplayTracker, observe_displays};
    use std::time::{Duration, Instant};
    use windows::Win32::{Foundation::WAIT_FAILED, UI::WindowsAndMessaging::*};

    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some("--once") {
        if arguments.next().is_some() {
            return Err("usage: displays [SECONDS>0 | --once]".into());
        }
        for observation in observe_displays()? {
            println!("{observation:?}");
        }
        return Ok(());
    }
    let seconds = first.map(|s| s.parse::<u64>()).transpose()?.unwrap_or(30);
    if seconds == 0 || arguments.next().is_some() {
        return Err("usage: displays [SECONDS>0 | --once]".into());
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or("duration too large")?;
    let mut tracker = DisplayTracker::new()?;
    let mut first = true;
    loop {
        let mut message = MSG::default();
        // SAFETY: This example owns its creating-thread message loop and storage.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                return Ok(());
            }
            // SAFETY: Dispatch only messages retrieved for this thread.
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if first || tracker.take_changed() {
            first = false;
            for display in tracker.refresh()? {
                let snapshot = display.snapshot()?;
                println!(
                    "id={} revision={} device={:?} bounds={:?} dpi={:?} primary={}",
                    snapshot.id.value(),
                    snapshot.revision,
                    snapshot.device_name,
                    snapshot.bounds,
                    snapshot.dpi,
                    snapshot.primary
                );
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let timeout = remaining.as_millis().max(1).min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: No handles; wait for this thread's messages or the example's
        // exit deadline. This is not a periodic topology query.
        if unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
            == WAIT_FAILED
        {
            return Err(windows::core::Error::from_thread().into());
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
