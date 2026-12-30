use super::*;
use crate::{ConnectionState, LockState};

fn snapshot(console: Option<u32>, lock: LockState) -> SessionSnapshot {
    SessionSnapshot {
        session_id: 7,
        state: ConnectionState::Active,
        lock,
        console_session_id: console,
        logon_time_100ns: 1,
        connect_time_100ns: 2,
        disconnect_time_100ns: 0,
        protocol: 0,
    }
}
fn observer() -> SessionObserver {
    SessionObserver {
        shared: Arc::new(Shared {
            state: Mutex::new(State {
                current: None,
                refreshing: false,
                signaled: false,
                revision: 0,
                pending: None,
                failure: None,
            }),
            event: event(true).unwrap(),
            stop: event(true).unwrap(),
        }),
        thread: None,
    }
}
#[test]
fn coalescing_keeps_transient_lock_and_takeover_without_unbounded_queue() {
    let observer = observer();
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        SessionCauses {
            initial: true,
            ..Default::default()
        },
    );
    observer.try_recv().unwrap();
    observer.shared.publish(
        snapshot(Some(7), LockState::Locked),
        notification(WTS_SESSION_LOCK),
    );
    for _ in 0..1_000 {
        observer.shared.publish(
            snapshot(Some(3), LockState::Unlocked),
            notification(WTS_SESSION_UNLOCK),
        );
    }
    let event = observer.try_recv().unwrap().unwrap();
    assert_eq!(event.snapshot.console_session_id, Some(3));
    assert_eq!(event.snapshot.lock, LockState::Unlocked);
    assert!(
        event.causes.lock
            && event.causes.unlock
            && event.causes.local_takeover
            && event.causes.console_changed
    );
    assert_eq!(event.revision, 1_002);
    assert!(observer.try_recv().unwrap().is_none());
    assert_eq!(
        // SAFETY: Test only reads its own live unnamed event with a zero wait.
        unsafe { WaitForSingleObject(observer.event(), 0) },
        WAIT_TIMEOUT
    );
}
#[test]
fn unlock_and_protocol_zero_do_not_prove_local_takeover() {
    let observer = observer();
    observer.shared.publish(
        snapshot(Some(3), LockState::Locked),
        SessionCauses {
            initial: true,
            ..Default::default()
        },
    );
    observer.try_recv().unwrap();
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        notification(WTS_SESSION_UNLOCK),
    );
    let change = observer.try_recv().unwrap().unwrap();
    assert!(change.causes.unlock);
    assert!(!change.causes.local_takeover);
}
#[test]
fn terminal_error_discards_stale_snapshot_and_remains_waitable() {
    let observer = observer();
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        SessionCauses::default(),
    );
    observer.shared.fail(Error::StaleSession);
    observer.shared.publish(
        snapshot(Some(7), LockState::Unlocked),
        SessionCauses::default(),
    );
    assert!(matches!(observer.try_recv(), Err(Error::StaleSession)));
    assert!(matches!(observer.current(), Err(Error::StaleSession)));
    assert_eq!(
        // SAFETY: Test only reads its own live unnamed event with a zero wait.
        unsafe { WaitForSingleObject(observer.event(), 0) },
        WAIT_OBJECT_0
    );
}
#[test]
fn wait_duration_rounds_up_and_never_becomes_infinite() {
    assert_eq!(wait_millis(Duration::ZERO), 0);
    assert_eq!(wait_millis(Duration::from_nanos(1)), 1);
    assert_eq!(wait_millis(Duration::from_micros(1_001)), 2);
    assert_eq!(wait_millis(Duration::MAX), INFINITE - 1);
}
#[test]
fn stop_immediately_invalidates_cached_state() {
    let observer = observer();
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        SessionCauses::default(),
    );
    observer.stop();
    assert!(matches!(observer.current(), Err(Error::Closed)));
}

#[test]
fn refresh_invalidates_old_facts_and_rearms_even_when_result_is_unchanged() {
    let observer = observer();
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        SessionCauses::default(),
    );
    observer.try_recv().unwrap();
    observer.shared.refreshing();
    assert!(matches!(observer.current(), Err(Error::StateChanged)));
    assert!(matches!(observer.try_recv(), Err(Error::StateChanged)));
    assert_eq!(
        // SAFETY: Test reads its own live event without waiting.
        unsafe { WaitForSingleObject(observer.event(), 0) },
        WAIT_TIMEOUT
    );
    observer.shared.publish(
        snapshot(Some(3), LockState::Unlocked),
        SessionCauses::default(),
    );
    assert_eq!(
        // SAFETY: Test reads its own live event without waiting.
        unsafe { WaitForSingleObject(observer.event(), 0) },
        WAIT_OBJECT_0
    );
    assert!(observer.current().is_ok());
    assert!(observer.try_recv().unwrap().is_some());
}
