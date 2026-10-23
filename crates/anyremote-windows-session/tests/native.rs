//! Read-only native checks. No lock, connect, launch or disconnect operations.
#![cfg(windows)]

use anyremote_windows_session::{Error, Session};
use std::time::Duration;

#[test]
#[ignore = "requires a logged-on interactive user session with WTS query access"]
fn current_lifetime_and_event_observer_agree() -> Result<(), Box<dyn std::error::Error>> {
    let session = Session::current()?;
    let reopened = Session::open_checked(session.identity())?;
    assert_eq!(session.identity(), reopened.identity());
    let mut observer = session.observe()?;
    let initial = observer.try_recv()?.expect("initial snapshot");
    assert!(initial.causes.initial);
    assert_eq!(initial.snapshot.session_id, session.id());
    assert_eq!(
        initial.snapshot.logon_time_100ns,
        session.identity().logon_time_100ns
    );
    assert_eq!(observer.current()?.session_id, session.id());
    observer.shutdown(Duration::from_secs(3))?;
    assert!(matches!(observer.current(), Err(Error::Closed)));
    Ok(())
}

#[test]
#[ignore = "requires a logged-on interactive user session with WTS query access"]
fn persisted_wrong_lifetime_cannot_be_reopened() -> Result<(), Box<dyn std::error::Error>> {
    let session = Session::current()?;
    let mut stale = session.identity().clone();
    stale.logon_time_100ns += 1;
    assert!(matches!(
        Session::open_checked(&stale),
        Err(Error::StaleSession)
    ));
    stale = session.identity().clone();
    stale.authentication_id ^= 1;
    assert!(matches!(
        Session::open_checked(&stale),
        Err(Error::StaleSession)
    ));
    Ok(())
}
