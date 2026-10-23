//! Observe one authorized foreground editor, then explicitly confirm cleanup.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_control::WindowTracker;
    use anyremote_windows_text::{Cleanup, Event, Options, Session};
    use windows::Win32::{
        Foundation::{HWND, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
    };
    let mut args = std::env::args().skip(1);
    let hwnd = args
        .next()
        .ok_or("usage: observe HWND DLL_PATH")?
        .parse::<usize>()?;
    let dll = args.next().ok_or("missing matching TIP DLL path")?;
    let tracker = WindowTracker::new()?;
    let session = Session::open(
        tracker.track(HWND(hwnd as *mut _))?,
        Options {
            tip_dll: dll.into(),
            deadline: std::time::Duration::from_secs(3),
        },
    )?;
    loop {
        // SAFETY: session retains its borrowed event for this bounded wait.
        if unsafe { WaitForSingleObject(session.event(), 10_000) } != WAIT_OBJECT_0 {
            return Err(
                "text worker did not finish within the example's deadline; cleanup is unconfirmed"
                    .into(),
            );
        }
        while let Some(event) = session.try_recv()? {
            match event {
                Event::Ready { .. } => session.refresh()?,
                Event::Context { context, .. } => {
                    println!("{}", context.diagnostic());
                    session.close();
                }
                Event::Failed { failure, .. } => eprintln!("{failure}"),
                Event::Closed {
                    cleanup: Cleanup::Complete,
                } => return Ok(()),
                Event::Closed {
                    cleanup: Cleanup::Pending,
                } => return Err("native text cleanup remains pending".into()),
                Event::Completed { .. } => {}
            }
        }
    }
}
#[cfg(not(windows))]
fn main() {
    eprintln!("this example requires Windows");
}
