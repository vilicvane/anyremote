//! Portable persistence and fact-model checks.
use anyremote_windows_session::*;

#[test]
fn persisted_identity_keeps_full_authentication_luid_and_logon_time() {
    let identity = SessionIdentity {
        session_id: 3,
        user_sid: "S-1-5-21-1-2-3-1001".into(),
        authentication_id: u64::MAX - 1,
        logon_time_100ns: 134_000_000_000_000_001,
    };
    let json = serde_json::to_string(&identity).unwrap();
    assert_eq!(
        serde_json::from_str::<SessionIdentity>(&json).unwrap(),
        identity
    );
    let mut reused = identity.clone();
    reused.logon_time_100ns += 1;
    assert_ne!(identity, reused);
    let mut another_logon = identity.clone();
    another_logon.authentication_id -= 1;
    assert_ne!(identity, another_logon);
}

#[test]
fn unknown_lock_is_not_an_unlocked_default_and_protocol_does_not_select_console() {
    let snapshot = SessionSnapshot {
        session_id: 2,
        state: ConnectionState::Active,
        lock: LockState::Unknown,
        console_session_id: None,
        logon_time_100ns: 1,
        connect_time_100ns: 1,
        disconnect_time_100ns: 0,
        protocol: 0,
    };
    assert!(!snapshot.is_console());
    let json = serde_json::to_string(&snapshot).unwrap();
    let restored: SessionSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.lock, LockState::Unknown);
    assert_eq!(restored, snapshot);
}
