//! Read-only WTS observation. Press Enter to stop. An optional argument selects a session.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_session::{Error, Session};
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::Arc,
        time::Duration,
    };
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    };

    let session = match std::env::args().nth(1) {
        Some(id) => Session::open(id.parse()?)?,
        None => Session::current()?,
    };
    println!("{}", serde_json::to_string(session.identity())?);
    let mut observer = session.observe()?;
    // SAFETY: Unnamed non-inheritable event, immediately transferred to OwnedHandle.
    let stop =
        Arc::new(unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None)?.0) });
    let input_stop = stop.clone();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_line(&mut String::new());
        // SAFETY: Arc retains the event until the read thread signals completion.
        unsafe {
            let _ = SetEvent(HANDLE(input_stop.as_raw_handle()));
        }
    });
    eprintln!("Read-only observation; press Enter to stop.");
    loop {
        match observer.try_recv() {
            Ok(Some(change)) => println!("{}", serde_json::to_string(&change)?),
            Ok(None) => {}
            Err(Error::StateChanged) => eprintln!("Session changed; awaiting fresh native facts."),
            Err(error) => return Err(error.into()),
        }
        // SAFETY: Both borrowed handles remain owned for this entire wait.
        let wake = unsafe {
            WaitForMultipleObjects(
                &[HANDLE(stop.as_raw_handle()), observer.event()],
                false,
                INFINITE,
            )
        };
        if wake == WAIT_OBJECT_0 {
            break;
        }
        if wake.0 != WAIT_OBJECT_0.0 + 1 {
            return Err(windows::core::Error::from_thread().into());
        }
    }
    observer.shutdown(Duration::from_secs(3))?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows.");
}
