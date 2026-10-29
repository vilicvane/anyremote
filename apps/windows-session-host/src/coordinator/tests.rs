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
