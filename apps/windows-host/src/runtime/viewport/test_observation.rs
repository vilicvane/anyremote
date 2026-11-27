//! Drive transient native placement reads on the fixture's private desktop.
use super::*;

pub(super) const BUDGET: Duration = Duration::from_secs(5);

pub(super) fn pump() {
    // SAFETY: dispatch only this fixture thread's own queue, bounded per call.
    unsafe {
        let mut message = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
}

pub(super) fn observe<T>(mut read: impl FnMut() -> Result<T>) -> T {
    let deadline = Instant::now() + BUDGET;
    loop {
        pump();
        match read() {
            Ok(value) => return value,
            Err(error) if transient_observation(&error) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("private placement observation: {error:#}"),
        }
    }
}

pub(super) fn observe_restore(mut step: impl FnMut() -> Result<RestoreStatus>) -> RestoreStatus {
    observe(|| match step()? {
        RestoreStatus::Pending(viewport_placement::PendingReason::Observation) => {
            Err(anyremote_windows_control::Error::StateChanged.into())
        }
        other => Ok(other),
    })
}
