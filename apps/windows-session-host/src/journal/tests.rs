use super::*;
use anyremote_windows_session::ConnectionState;

fn journal() -> Journal {
    Journal {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 1,
        session: SessionIdentity {
            session_id: 1,
            user_sid: "S-1-5-21-1".into(),
            authentication_id: 42,
            logon_time_100ns: 700,
        },
        original: SessionSnapshot {
            session_id: 1,
            state: ConnectionState::Active,
            lock: LockState::Unlocked,
            console_session_id: Some(1),
            logon_time_100ns: 700,
            connect_time_100ns: 701,
            disconnect_time_100ns: 0,
            protocol: 0,
        },
        controller_pid: 10,
        controller_created_100ns: 800,
        input_backend: crate::control_model::InputBackend::MediumOnly,
        activation_may_have_been_sent: false,
        activation_deadline_tick_ms: 0,
        admitted_connect_time_100ns: 0,
        directory: std::env::current_dir().unwrap(),
        host: None,
        phase: Phase::Active,
        provider_requested: true,
        agent_launch_requested: true,
        launch_recovery: LaunchRecovery::Clear,
        agent_cleaned: false,
        provider_done: false,
        local_takeover: false,
        handoff_ambiguous: false,
        console_restored: false,
        failure: None,
    }
}

#[test]
fn new_scope_and_activation_facts_are_required_not_defaulted() {
    for field in [
        "input_backend",
        "activation_may_have_been_sent",
        "activation_deadline_tick_ms",
        "admitted_connect_time_100ns",
    ] {
        let mut value = serde_json::to_value(journal()).unwrap();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<Journal>(value).is_err(),
            "missing {field}"
        );
    }
}

#[test]
fn activation_intent_requires_exact_high_owner_epoch_and_cutoff() {
    let mut state = journal();
    state.activation_may_have_been_sent = true;
    state.activation_deadline_tick_ms = 10_000;
    state.admitted_connect_time_100ns = 702;
    assert!(state.validate().is_err());
    state.input_backend = crate::control_model::InputBackend::DesktopHigh {
        installed_broker: state.directory.join("installed.exe"),
    };
    assert!(state.validate().is_err());
    state.host = Some(ProcessIdentity {
        pid: 25,
        creation_time_100ns: 900,
        session: state.session.clone(),
    });
    state.validate().unwrap();
    let saved: Journal = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(saved.activation_may_have_been_sent);
    assert_eq!(saved.admitted_connect_time_100ns, 702);
    assert!(saved.require_complete().is_err());
    state.activation_may_have_been_sent = false;
    assert!(state.validate().is_err());
}

#[test]
fn complete_requires_independent_cleanup_close_and_console_proofs() {
    let mut state = journal();
    assert!(state.require_complete().is_err());
    state.agent_cleaned = true;
    assert!(state.require_complete().is_err());
    state.provider_done = true;
    assert!(state.require_complete().is_err());
    state.console_restored = true;
    state.phase = Phase::Complete;
    state.validate().unwrap();
}

#[test]
fn host_exit_or_missing_host_identity_does_not_establish_input_cleanup() {
    let mut state = journal();
    state.provider_done = true;
    state.console_restored = true;
    assert!(state.require_complete().is_err());
    state.host = Some(ProcessIdentity {
        pid: 25,
        creation_time_100ns: 900,
        session: state.session.clone(),
    });
    assert!(state.require_complete().is_err());
    state.agent_cleaned = true;
    state.require_complete().unwrap();
}

#[test]
fn persisted_cleanup_survives_host_exit_before_provider_and_console_restore() {
    let mut state = journal();
    state.host = Some(ProcessIdentity {
        pid: 25,
        creation_time_100ns: 900,
        session: state.session.clone(),
    });
    state.agent_cleaned = true;
    state.phase = Phase::ClosingProvider;
    // A new controller loads the durable proof after both old processes exit.
    let mut recovered: Journal =
        serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    recovered.validate().unwrap();
    assert!(recovered.host.is_some());
    assert!(recovered.recovery_host().is_none());
    assert!(recovered.require_complete().is_err());
    recovered.provider_done = true;
    assert!(recovered.require_complete().is_err());
    recovered.console_restored = true;
    recovered.phase = Phase::Complete;
    recovered.validate().unwrap();
}

#[test]
fn crash_before_persisting_cleanup_keeps_host_dependency_and_pending_proof() {
    let mut state = journal();
    state.host = Some(ProcessIdentity {
        pid: 25,
        creation_time_100ns: 900,
        session: state.session.clone(),
    });
    state.phase = Phase::CleaningAgent;
    let mut recovered: Journal =
        serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert_eq!(recovered.recovery_host(), recovered.host.as_ref());
    // Even later native closure/console observations do not imply input cleanup.
    recovered.provider_done = true;
    recovered.console_restored = true;
    recovered.fail("host lifetime no longer exists; cleanup is unproven".into());
    recovered.validate().unwrap();
    assert!(recovered.require_complete().is_err());
    assert_eq!(recovered.phase, Phase::Pending);
}

#[test]
fn human_takeover_does_not_restore_the_old_lock_or_relax_cleanup() {
    let mut state = journal();
    state.original.lock = LockState::Locked;
    state.local_takeover = true;
    assert!(state.require_automatic_return().is_err());
    state.console_restored = true;
    assert!(state.require_complete().is_err());
    state.agent_cleaned = true;
    state.provider_done = true;
    state.require_complete().unwrap();
}

#[test]
fn ambiguous_handoff_survives_reload_without_authorizing_lock_or_completion() {
    let mut state = journal();
    state.handoff_ambiguous = true;
    state.agent_cleaned = true;
    state.provider_done = true;
    state.console_restored = true;
    let recovered: Journal = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(!recovered.local_takeover);
    assert!(recovered.require_complete().is_err());
    let mut old = serde_json::to_value(&state).unwrap();
    old.as_object_mut().unwrap().remove("handoff_ambiguous");
    assert!(serde_json::from_value::<Journal>(old).is_err());
}

#[test]
fn start_requires_active_unlocked_before_mutation() {
    let mut snapshot = journal().original;
    require_startable(&snapshot).unwrap();
    for lock in [LockState::Locked, LockState::Unknown] {
        snapshot.lock = lock;
        assert!(require_startable(&snapshot).is_err());
    }
    snapshot.lock = LockState::Unlocked;
    for state in [
        ConnectionState::Disconnected,
        ConnectionState::Connected,
        ConnectionState::Init,
    ] {
        snapshot.state = state;
        assert!(require_startable(&snapshot).is_err());
    }
}

#[test]
fn locked_history_never_authorizes_automatic_provider_or_console_return() {
    let mut state = journal();
    state.agent_cleaned = true;
    state.provider_done = true;
    state.console_restored = true;
    state.original.lock = LockState::Locked;
    assert!(state.require_complete().is_err());
    assert!(state.require_automatic_return().is_err());
    state.local_takeover = true;
    state.require_complete().unwrap();
    assert!(state.require_automatic_return().is_err());
}

#[test]
fn unresolved_launch_is_required_durable_and_blocks_all_return_paths() {
    let mut state = journal();
    let identity = ProcessLifetimeIdentity {
        pid: 25,
        creation_time_100ns: 900,
    };
    for launch in [LaunchRecovery::Unknown, LaunchRecovery::Suspended(identity)] {
        state.launch_recovery = launch;
        let recovered: Journal =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        recovered.validate().unwrap();
        assert_eq!(recovered.launch_recovery, state.launch_recovery);
        assert!(recovered.require_launch_settled().is_err());
        assert!(recovered.require_automatic_return().is_err());
        assert!(recovered.require_complete().is_err());
        assert!(recovered.recovery_host().is_none());
    }
    let mut old = serde_json::to_value(&state).unwrap();
    old.as_object_mut().unwrap().remove("launch_recovery");
    assert!(serde_json::from_value::<Journal>(old).is_err());
}

#[test]
fn suspended_cleanup_is_never_a_running_or_cleaned_host() {
    let mut state = journal();
    state.launch_recovery = LaunchRecovery::Suspended(ProcessLifetimeIdentity {
        pid: 25,
        creation_time_100ns: 900,
    });
    state.validate().unwrap();
    state.agent_cleaned = true;
    assert!(state.validate().is_err());
    state.agent_cleaned = false;
    state.host = Some(ProcessIdentity {
        pid: 25,
        creation_time_100ns: 900,
        session: state.session.clone(),
    });
    assert!(state.validate().is_err());
}

#[test]
fn journal_rejects_another_logon_and_preserves_bounded_failure_diagnostics() {
    let mut state = journal();
    state.original.logon_time_100ns += 1;
    assert!(state.validate().is_err());
    state.original.logon_time_100ns -= 1;
    state.fail("原始 native failure 0x80070005 ".repeat(500));
    state.validate().unwrap();
    assert_eq!(state.phase, Phase::Pending);
    assert!(state.failure.unwrap().contains("0x80070005"));
}
