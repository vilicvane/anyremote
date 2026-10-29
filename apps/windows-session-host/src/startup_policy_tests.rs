use super::*;
use anyremote_windows_session::SessionCauses;

fn identity() -> SessionIdentity {
    SessionIdentity {
        session_id: 1,
        user_sid: "S-1-5-21-1".into(),
        authentication_id: 42,
        logon_time_100ns: 700,
    }
}

fn snapshot(console: Option<u32>, lock: LockState) -> SessionSnapshot {
    SessionSnapshot {
        session_id: 1,
        state: ConnectionState::Active,
        lock,
        console_session_id: console,
        logon_time_100ns: 700,
        connect_time_100ns: 701,
        disconnect_time_100ns: 0,
        protocol: 0,
    }
}

fn change(snapshot: SessionSnapshot, causes: SessionCauses) -> SessionChange {
    SessionChange {
        revision: 2,
        snapshot,
        causes,
    }
}

fn policy() -> StartupPolicy {
    StartupPolicy::new(identity(), snapshot(Some(1), LockState::Unlocked))
}

fn both_ready(policy: &mut StartupPolicy) {
    policy.signal(Signal::Ready);
    policy.signal(Signal::DisplayReady);
}

#[test]
fn original_locked_and_setup_lock_hints_do_not_grant_or_revoke() {
    for original_lock in [LockState::Locked, LockState::Unlocked] {
        let mut policy = StartupPolicy::new(identity(), snapshot(Some(1), original_lock));
        let mut transition = snapshot(Some(2), LockState::Locked);
        transition.state = ConnectionState::Disconnected;
        policy.observe(&change(
            transition,
            SessionCauses {
                lock: true,
                console_disconnect: true,
                ..Default::default()
            },
        ));
        both_ready(&mut policy);
        assert_eq!(policy.rejection(), None);
        assert!(!policy.can_launch());
        policy.observe(&change(
            snapshot(Some(2), LockState::Unlocked),
            SessionCauses {
                remote_connect: true,
                unlock: true,
                ..Default::default()
            },
        ));
        assert!(policy.can_launch());
        assert!(!policy.local_takeover());
    }
}

#[test]
fn duplicate_initial_console_connect_is_not_human_takeover() {
    let mut policy = policy();
    policy.observe(&change(
        snapshot(Some(1), LockState::Unlocked),
        SessionCauses {
            console_connect: true,
            local_takeover: true,
            ..Default::default()
        },
    ));
    assert_eq!(policy.rejection(), None);
    assert!(!policy.local_takeover());
    both_ready(&mut policy);
    assert!(!policy.can_launch());
    policy.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses {
            remote_connect: true,
            ..Default::default()
        },
    ));
    assert!(policy.can_launch());
}

#[test]
fn console_transition_none_neither_grants_nor_arms_takeover() {
    let mut policy = policy();
    both_ready(&mut policy);
    policy.observe(&change(
        snapshot(None, LockState::Unlocked),
        SessionCauses::default(),
    ));
    assert!(!policy.can_launch());
    policy.observe(&change(
        snapshot(Some(1), LockState::Unlocked),
        SessionCauses {
            console_connect: true,
            local_takeover: true,
            ..Default::default()
        },
    ));
    assert_eq!(policy.rejection(), None);
    assert!(!policy.local_takeover());
}

#[test]
fn actual_remote_then_console_return_is_sticky_even_if_ready_also_arrives() {
    for signals_first in [true, false] {
        let mut policy = policy();
        policy.observe(&change(
            snapshot(Some(2), LockState::Unlocked),
            SessionCauses::default(),
        ));
        if signals_first {
            both_ready(&mut policy);
        }
        policy.observe(&change(
            snapshot(Some(1), LockState::Unlocked),
            SessionCauses {
                console_connect: true,
                local_takeover: true,
                ..Default::default()
            },
        ));
        both_ready(&mut policy);
        policy.observe(&change(
            snapshot(Some(2), LockState::Unlocked),
            SessionCauses::default(),
        ));
        assert_eq!(policy.rejection(), Some(Rejection::ConfirmedLocalTakeover));
        assert!(policy.local_takeover());
        assert!(!policy.can_launch());
    }
}

#[test]
fn failure_does_not_erase_a_simultaneous_confirmed_takeover() {
    let mut policy = policy();
    policy.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses::default(),
    ));
    policy.signal(Signal::Failed);
    policy.observe(&change(
        snapshot(Some(1), LockState::Unlocked),
        SessionCauses {
            local_takeover: true,
            ..Default::default()
        },
    ));
    assert_eq!(policy.rejection(), Some(Rejection::ProviderFailed));
    assert!(policy.local_takeover());
    assert!(!policy.can_launch());
}

#[test]
fn cancellation_during_refresh_cannot_prove_no_local_takeover() {
    for signal in [Signal::Done, Signal::Failed, Signal::ReturnRequested] {
        let mut policy = policy();
        policy.signal(signal);
        policy.invalidate();
        assert!(policy.ambiguous_handoff());
        assert!(!policy.local_takeover());
        both_ready(&mut policy);
        assert!(!policy.can_launch());
    }
    let mut failed = policy();
    failed.observation_failed();
    assert!(failed.ambiguous_handoff());
    assert_eq!(failed.rejection(), Some(Rejection::ObservationFailed));
}

#[test]
fn coalesced_order_ambiguity_is_not_falsely_a_confirmed_takeover() {
    let mut policy = policy();
    policy.signal(Signal::ReturnRequested);
    policy.observe(&change(
        snapshot(Some(1), LockState::Locked),
        SessionCauses {
            remote_connect: true,
            console_connect: true,
            local_takeover: true,
            ..Default::default()
        },
    ));
    assert!(policy.ambiguous_handoff());
    assert!(!policy.local_takeover());
    assert_eq!(policy.rejection(), Some(Rejection::ReturnRequested));
    both_ready(&mut policy);
    assert!(!policy.can_launch());
}

#[test]
fn readiness_needs_both_signals_and_current_verified_remote_state() {
    let mut policy = policy();
    policy.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses {
            remote_connect: true,
            ..Default::default()
        },
    ));
    policy.signal(Signal::Ready);
    assert!(!policy.can_launch());
    policy.signal(Signal::DisplayReady);
    assert!(policy.can_launch());
    policy.invalidate();
    assert!(!policy.can_launch());
    policy.observe(&change(
        snapshot(Some(2), LockState::Locked),
        SessionCauses {
            lock: true,
            ..Default::default()
        },
    ));
    assert!(!policy.can_launch());
    policy.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses::default(),
    ));
    assert!(policy.can_launch());
}

#[test]
fn cancellation_logoff_and_full_identity_drift_cannot_be_overridden_by_ready() {
    for signal in [Signal::Done, Signal::Failed, Signal::ReturnRequested] {
        let mut policy = policy();
        policy.observe(&change(
            snapshot(Some(2), LockState::Unlocked),
            SessionCauses {
                remote_connect: true,
                ..Default::default()
            },
        ));
        both_ready(&mut policy);
        policy.signal(signal);
        both_ready(&mut policy);
        assert!(!policy.can_launch());
    }
    let mut logged_off = policy();
    both_ready(&mut logged_off);
    logged_off.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses {
            logoff: true,
            ..Default::default()
        },
    ));
    assert_eq!(logged_off.rejection(), Some(Rejection::Logoff));
    for mutate in [
        (|i: &mut SessionIdentity| i.authentication_id += 1) as fn(&mut SessionIdentity),
        |i| i.user_sid.push('2'),
        |i| i.session_id += 1,
        |i| i.logon_time_100ns += 1,
    ] {
        let mut policy = policy();
        policy.observe(&change(
            snapshot(Some(2), LockState::Unlocked),
            SessionCauses {
                remote_connect: true,
                ..Default::default()
            },
        ));
        both_ready(&mut policy);
        let mut other = identity();
        mutate(&mut other);
        policy.verify_identity(&other);
        assert_eq!(policy.rejection(), Some(Rejection::IdentityChanged));
        assert!(!policy.can_launch());
    }
}

#[test]
fn current_remote_snapshot_waits_for_its_delayed_connect_notification() {
    let mut policy = policy();
    both_ready(&mut policy);
    let mut remote = snapshot(Some(2), LockState::Unlocked);
    remote.connect_time_100ns = 134377382307250613;
    let mut disconnected = change(
        remote.clone(),
        SessionCauses {
            console_disconnect: true,
            console_changed: true,
            ..Default::default()
        },
    );
    disconnected.revision = 2;
    policy.observe(&disconnected);
    assert!(!policy.can_launch());
    // The coordinator's full identity recheck supplies no notification receipt.
    policy.observe(&change(remote.clone(), SessionCauses::default()));
    assert!(!policy.can_launch());

    let mut connected = change(
        remote,
        SessionCauses {
            remote_connect: true,
            lock: true,
            unlock: true,
            ..Default::default()
        },
    );
    connected.revision = 3;
    policy.observe(&connected);
    assert_eq!(policy.rejection(), None);
    assert!(policy.can_launch());
}

#[test]
fn initial_remote_snapshot_is_not_a_receipt_for_this_startup() {
    let remote = snapshot(Some(2), LockState::Unlocked);
    let mut policy = StartupPolicy::new(identity(), remote.clone());
    both_ready(&mut policy);
    assert!(!policy.can_launch());
    policy.observe(&change(remote, SessionCauses::default()));
    assert!(!policy.can_launch());
}

#[test]
fn local_return_before_remote_connect_receipt_still_rejects_startup() {
    let mut policy = policy();
    both_ready(&mut policy);
    policy.observe(&change(
        snapshot(Some(2), LockState::Unlocked),
        SessionCauses {
            console_disconnect: true,
            ..Default::default()
        },
    ));
    assert!(!policy.can_launch());
    policy.observe(&change(
        snapshot(Some(1), LockState::Unlocked),
        SessionCauses::default(),
    ));
    assert!(policy.local_takeover());
    assert_eq!(policy.rejection(), Some(Rejection::ConfirmedLocalTakeover));
}

#[test]
fn connect_receipt_cannot_cross_disconnect_or_connection_epoch() {
    for (disconnect, change_epoch) in [(true, false), (false, true), (true, true)] {
        let mut policy = policy();
        both_ready(&mut policy);
        let mut remote = snapshot(Some(2), LockState::Unlocked);
        policy.observe(&change(
            remote.clone(),
            SessionCauses {
                remote_connect: true,
                ..Default::default()
            },
        ));
        assert!(policy.can_launch());
        if change_epoch {
            remote.connect_time_100ns += 1;
        }
        policy.observe(&change(
            remote.clone(),
            SessionCauses {
                remote_disconnect: disconnect,
                ..Default::default()
            },
        ));
        assert!(!policy.can_launch());
        policy.observe(&change(remote.clone(), SessionCauses::default()));
        assert!(!policy.can_launch());
        policy.observe(&change(
            remote,
            SessionCauses {
                remote_connect: true,
                ..Default::default()
            },
        ));
        assert!(policy.can_launch());
    }
}

#[test]
fn coalesced_connect_and_disconnect_cannot_invent_transition_order() {
    let mut policy = policy();
    both_ready(&mut policy);
    let remote = snapshot(Some(2), LockState::Unlocked);
    policy.observe(&change(
        remote.clone(),
        SessionCauses {
            remote_connect: true,
            ..Default::default()
        },
    ));
    assert!(policy.can_launch());
    policy.observe(&change(
        remote.clone(),
        SessionCauses {
            remote_connect: true,
            remote_disconnect: true,
            ..Default::default()
        },
    ));
    assert!(!policy.can_launch());
    policy.observe(&change(remote, SessionCauses::default()));
    assert!(!policy.can_launch());
}
