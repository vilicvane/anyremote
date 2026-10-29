use super::*;
use anyremote_windows_session::{
    ConnectionState, ProcessIdentity, SessionIdentity, SessionSnapshot,
};
use std::{
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::Command,
};
use windows::{
    Win32::{
        Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, ERROR_ACCESS_DENIED},
        System::Threading::{CREATE_NO_WINDOW, CreateEventW, SetEvent},
    },
    core::PCWSTR,
};

fn journal() -> Journal {
    let session = SessionIdentity {
        session_id: 1,
        user_sid: "S-1-5-21-1".into(),
        authentication_id: 42,
        logon_time_100ns: 700,
    };
    Journal {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 1,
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
        host: Some(ProcessIdentity {
            pid: 25,
            creation_time_100ns: 900,
            session: session.clone(),
        }),
        session,
        controller_pid: 10,
        controller_created_100ns: 800,
        input_backend: InputBackend::MediumOnly,
        activation_may_have_been_sent: false,
        activation_deadline_tick_ms: 0,
        admitted_connect_time_100ns: 0,
        directory: std::env::current_dir().unwrap(),
        phase: Phase::LaunchingAgent,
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
fn activation_cutoff_uses_shared_host_deadline_even_when_receipt_is_delayed() {
    // H starts connect before B authenticates/accepts; no shared process clock origin is invented.
    let h_connect = 1_000;
    let b_accept = 2_000;
    let h_deadline = h_connect + 140_000;
    let b_deadline = b_accept + 155_000;
    for observed in [3_000, 50_000, 130_000] {
        let prepared = prepared_cutoff(h_deadline, observed).unwrap();
        let cutoff = activation_cutoff(observed + 1_000, Some(prepared));
        assert!(cutoff <= h_deadline - 5_000);
        assert!(h_deadline + 5_000 < b_deadline);
        assert!(cutoff <= observed + 130_000);
        assert!(cutoff <= observed + 1_000 + 120_000);
    }
    assert!(prepared_cutoff(h_deadline, h_deadline - 5_000).is_err());
    assert_eq!(activation_cutoff(9_000, None), 129_000); // Medium remains one handoff budget.
}

#[test]
fn activation_and_installation_do_not_inherit_user_modify_access() {
    assert_eq!(agent_event_policy(AgentSignal::InputPrepared), (2, true));
    assert_eq!(agent_event_policy(AgentSignal::Activate), (0x100000, true));
    assert_eq!(
        agent_event_policy(AgentSignal::StartupClaim),
        (0x100000, false)
    );
    assert_eq!(agent_event_policy(AgentSignal::Cleaned), (0x100002, true));
}

fn local_events() -> Events {
    let event = || {
        // SAFETY: each fresh unnamed manual-reset event is owned by this test.
        Handle(unsafe { CreateEventW(None, true, false, None).unwrap() })
    };
    Events {
        installation_ready: event(),
        provider: std::array::from_fn(|_| event()),
        agent: std::array::from_fn(|_| event()),
    }
}

#[test]
fn startup_cancellation_wins_over_simultaneous_preparation_signals() {
    for cancellation in [
        AgentSignal::Revoke,
        AgentSignal::ReturnRequested,
        AgentSignal::Stop,
    ] {
        let events = local_events();
        require_startup_authority(&events, None).unwrap();
        native::signal(events.installation_ready.0).unwrap();
        native::signal(events.a(AgentSignal::InputPrepared)).unwrap();
        native::signal(events.a(AgentSignal::Ready)).unwrap();
        native::signal(events.a(cancellation)).unwrap();
        assert!(require_startup_authority(&events, None).is_err());
        let error =
            wait_installation(&events, Instant::now() + Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.to_string(), "startup canceled");
    }
}

#[test]
fn revoke_alone_wakes_installation_wait_without_go() {
    let events = local_events();
    let raw = events.a(AgentSignal::Revoke).0 as usize;
    let child = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        native::signal(HANDLE(raw as *mut _)).unwrap();
    });
    let error = wait_installation(&events, Instant::now() + Duration::from_secs(1)).unwrap_err();
    child.join().unwrap();
    assert_eq!(error.to_string(), "startup canceled");
    assert!(!signaled(events.installation_ready.0).unwrap());
}

#[test]
fn ended_provider_cannot_record_connect_intent_or_override_preparation() {
    for terminal in [Signal::Failed, Signal::Done] {
        for prior_intent in [false, true] {
            let events = local_events();
            let mut state = journal();
            state.phase = Phase::PreparingInput;
            state.provider_requested = prior_intent;
            native::signal(events.a(AgentSignal::InputPrepared)).unwrap();
            native::signal(events.p(terminal)).unwrap();
            assert!(
                request_provider_connect(&mut state, &events, None, tick_ms() + 1_000).is_err()
            );
            assert_eq!(state.provider_requested, prior_intent);
            assert_eq!(state.phase, Phase::PreparingInput);
            assert!(!signaled(events.p(Signal::Connect)).unwrap());
            assert!(
                !state.provider_done,
                "terminal event alone is not Close proof"
            );
        }
    }
}

#[test]
fn expired_connect_cutoff_cannot_record_an_intent() {
    let events = local_events();
    let mut state = journal();
    state.provider_requested = false;
    let phase = state.phase;
    let error = request_provider_connect(&mut state, &events, None, 0).unwrap_err();
    assert_eq!(error.to_string(), "Connect cutoff expired");
    assert!(!state.provider_requested);
    assert_eq!(state.phase, phase);
    assert!(!signaled(events.p(Signal::Connect)).unwrap());
}

#[test]
fn provider_terminal_events_wake_local_consent_without_input_prepared() {
    for terminal in [Signal::Failed, Signal::Done] {
        for include_prepared in [false, true] {
            let events = local_events();
            let dormant = local_events();
            let raw = events.p(terminal).0 as usize;
            let worker = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                native::signal(HANDLE(raw as *mut _)).unwrap();
            });
            let observed = startup::wait_preparation_change(
                &events,
                dormant.a(AgentSignal::Stop),
                dormant.a(AgentSignal::Ready),
                include_prepared,
                Instant::now() + Duration::from_secs(1),
            );
            worker.join().unwrap();
            observed.unwrap();
            assert!(require_startup_authority(&events, None).is_err());
            assert!(!signaled(events.a(AgentSignal::InputPrepared)).unwrap());
            assert!(!signaled(events.p(Signal::Connect)).unwrap());
        }
    }
}

#[test]
fn provider_terminal_events_wake_installation_without_go() {
    for terminal in [Signal::Failed, Signal::Done] {
        let events = local_events();
        let raw = events.p(terminal).0 as usize;
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            native::signal(HANDLE(raw as *mut _)).unwrap();
        });
        let observed = wait_installation(&events, Instant::now() + Duration::from_secs(1));
        worker.join().unwrap();
        assert!(observed.unwrap_err().to_string().starts_with("provider "));
        assert!(!signaled(events.installation_ready.0).unwrap());
    }
}

#[test]
fn admitted_high_remote_epoch_is_sticky_but_medium_has_no_activation_fact() {
    let mut state = journal();
    let mut change = SessionChange {
        revision: 1,
        snapshot: state.original.clone(),
        causes: Default::default(),
    };
    change.snapshot.console_session_id = Some(2);
    change.snapshot.connect_time_100ns = 900;
    assert!(!record_authority_change(&mut state, &change));
    state.activation_may_have_been_sent = true;
    state.admitted_connect_time_100ns = 900;
    assert!(!record_authority_change(&mut state, &change));
    change.causes.remote_disconnect = true;
    assert!(record_authority_change(&mut state, &change));
    change.causes.remote_disconnect = false;
    change.snapshot.connect_time_100ns = 901;
    assert!(record_authority_change(&mut state, &change));
}

#[test]
fn cleanup_wait_accepts_late_signal_and_prioritizes_proof_over_simultaneous_exit() {
    // SAFETY: fresh unnamed manual-reset events owned by this test.
    let cleaned = Handle(unsafe { CreateEventW(None, true, false, None).unwrap() });
    // SAFETY: fresh unnamed event stands in for the signaled retained lifetime.
    let exited = Handle(unsafe { CreateEventW(None, true, true, None).unwrap() });
    assert!(
        await_agent_cleaned(
            cleaned.0,
            Some(exited.0),
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
    native::signal(cleaned.0).unwrap();
    await_agent_cleaned(
        cleaned.0,
        Some(exited.0),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    // SAFETY: retained event is reset only by the owning test.
    unsafe {
        windows::Win32::System::Threading::ResetEvent(cleaned.0).unwrap();
    }
    let raw = cleaned.0.0 as usize;
    let child = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        native::signal(HANDLE(raw as *mut _)).unwrap();
    });
    await_agent_cleaned(cleaned.0, None, Instant::now() + Duration::from_secs(1)).unwrap();
    child.join().unwrap();
}

#[test]
#[ignore = "isolated event-signaling child, invoked by its parent test"]
fn startup_cleanup_signal_child() {
    let name = std::env::var("ANYREMOTE_TEST_STARTUP_CLEANED_EVENT").unwrap();
    let event = native::open_event(&name, true).unwrap();
    native::signal(event.0).unwrap();
}

#[test]
fn startup_failure_persists_signal_after_signaling_process_exits() {
    let name = format!(
        "Local\\AnyRemote.StartupCleanupTest.{}",
        native::uuid().unwrap()
    );
    let text = native::wide(&name).unwrap();
    // SAFETY: the unique terminated name is live; this test owns the new event.
    let event = Handle(unsafe { CreateEventW(None, true, false, PCWSTR(text.as_ptr())).unwrap() });
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "coordinator::tests::startup_cleanup_signal_child",
        ])
        .env("ANYREMOTE_TEST_STARTUP_CLEANED_EVENT", &name)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let waited = native::wait(
        &[HANDLE(child.as_raw_handle())],
        Some(Instant::now() + Duration::from_secs(10)),
    );
    if let Err(error) = waited {
        let _ = child.kill();
        let _ = child.wait();
        panic!("isolated cleanup-signaling child failed to exit: {error:#}");
    }
    assert!(child.wait().unwrap().success());
    drop(child);

    let mut state = journal();
    let failure = anyhow::anyhow!("host exited before Ready");
    assert!(record_start_failure(&mut state, &failure, || signaled(event.0)).is_none());
    // Manual-reset proof is still present after both the writer handle and its
    // process exit. Serializing the Pending journal must retain it for recovery.
    assert!(signaled(event.0).unwrap());
    let mut recovered: Journal =
        serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    recovered.validate().unwrap();
    assert_eq!(recovered.phase, Phase::Pending);
    assert_eq!(
        recovered.failure.as_deref(),
        Some("host exited before Ready")
    );
    assert!(recovered.agent_cleaned);
    assert!(recovered.recovery_host().is_none());
    assert!(recovered.require_complete().is_err());
    recovered.provider_done = true;
    recovered.console_restored = true;
    recovered.require_complete().unwrap();
}

#[test]
fn startup_failure_without_signal_does_not_infer_cleanup_from_host_identity() {
    for missing_host in [false, true] {
        let mut state = journal();
        if missing_host {
            state.host = None;
        }
        record_start_failure(
            &mut state,
            &anyhow::anyhow!("host exited before Ready"),
            || Ok(false),
        );
        let mut recovered: Journal =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        recovered.provider_done = true;
        recovered.console_restored = true;
        assert!(!recovered.agent_cleaned);
        assert!(recovered.require_complete().is_err());
        assert_eq!(recovered.phase, Phase::Pending);
        assert_eq!(recovered.recovery_host(), recovered.host.as_ref());
    }
}

#[test]
fn startup_failure_never_observes_cleanup_before_launch_is_settled() {
    let mut absent = journal();
    absent.agent_launch_requested = false;
    absent.host = None;
    let mut unknown = journal();
    unknown.launch_recovery = LaunchRecovery::Unknown;
    unknown.host = None;
    let mut suspended = unknown.clone();
    suspended.launch_recovery =
        LaunchRecovery::Suspended(anyremote_windows_session::ProcessLifetimeIdentity {
            pid: 25,
            creation_time_100ns: 900,
        });
    for mut state in [absent, unknown, suspended] {
        record_start_failure(&mut state, &anyhow::anyhow!("launch failed"), || {
            panic!("must not adopt cleanup for an absent or unresolved launch")
        });
        assert!(!state.agent_cleaned);
        state.validate().unwrap();
    }
}

#[test]
fn cleanup_observation_failure_keeps_original_cause_and_pending_proof() {
    let mut state = journal();
    let failure = anyhow::anyhow!("launcher JSON is malformed");
    let diagnostic = record_start_failure(&mut state, &failure, || {
        Err(anyhow::anyhow!("event observation failed"))
    });
    assert_eq!(diagnostic.as_deref(), Some("event observation failed"));
    assert_eq!(failure.to_string(), "launcher JSON is malformed");
    let reason = state.failure.as_deref().unwrap();
    assert!(reason.starts_with("launcher JSON is malformed;"));
    assert!(reason.contains("event observation failed"));
    assert!(!state.agent_cleaned);
    assert_eq!(state.recovery_host(), state.host.as_ref());
    state.validate().unwrap();
}

#[test]
fn later_start_failure_preserves_already_recorded_cleanup() {
    let mut state = journal();
    state.agent_cleaned = true;
    record_start_failure(
        &mut state,
        &anyhow::anyhow!("provider close failed"),
        || panic!("durable cleanup needs no further native observation"),
    );
    assert!(state.agent_cleaned);
    assert!(state.recovery_host().is_none());
    assert!(state.require_complete().is_err());
}

#[test]
fn startup_claim_is_consumed_once_without_permission_to_rearm() {
    let (access, manual_reset) = agent_event_policy(AgentSignal::StartupClaim);
    // SAFETY: the test owns this fresh unnamed event, configured like StartupClaim.
    let owner = Handle(unsafe { CreateEventW(None, manual_reset, false, None).unwrap() });
    let mut copied = HANDLE::default();
    // SAFETY: the original remains owned here; a separate output receives a
    // reduced-rights duplicate with exactly the coordinator's host-side rights.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            owner.0,
            GetCurrentProcess(),
            &mut copied,
            access,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
        .unwrap();
    }
    let consumer = Handle(copied);
    assert!(!signaled(consumer.0).unwrap());
    native::signal(owner.0).unwrap();
    drop(owner);
    assert!(signaled(consumer.0).unwrap());
    assert!(!signaled(consumer.0).unwrap());
    // SAFETY: the retained event is valid, but intentionally lacks modify rights.
    let denied = unsafe { SetEvent(consumer.0) }.unwrap_err();
    assert_eq!(
        denied.code(),
        windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    );
    assert!(!signaled(consumer.0).unwrap());
}

#[test]
fn post_launch_lock_is_not_canceled_by_unlock_or_same_connection_epoch() {
    let mut state = journal();
    let mut remote = state.original.clone();
    remote.console_session_id = Some(2);
    let setup = SessionChange {
        revision: 3,
        snapshot: remote.clone(),
        causes: anyremote_windows_session::SessionCauses {
            remote_connect: true,
            lock: true,
            unlock: true,
            ..Default::default()
        },
    };
    let mut policy = StartupPolicy::new(state.session.clone(), state.original.clone());
    policy.signal(startup_policy::Signal::Ready);
    policy.signal(startup_policy::Signal::DisplayReady);
    policy.observe(&setup);
    assert!(policy.can_launch());

    let mut later = setup;
    later.revision += 1;
    later.causes.remote_connect = false;
    assert_eq!(later.snapshot.connect_time_100ns, remote.connect_time_100ns);
    assert_eq!(later.snapshot.lock, LockState::Unlocked);
    assert!(record_authority_change(&mut state, &later));
    assert!(!state.local_takeover);
}
