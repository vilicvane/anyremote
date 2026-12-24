use super::*;
use windows::Win32::Foundation::{
    DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, ERROR_ACCESS_DENIED, WAIT_EVENT, WAIT_TIMEOUT,
};

fn granted() -> Authority {
    Authority {
        observer: None,
        control: None,
        mode_epoch: Arc::new(()),
        status: WindowsSessionInfo {
            windows_session_id: 2,
            session_identity: "a".repeat(64),
            generation: 9,
            revision: 1,
            state: State::RemoteAllowed,
            reason: None,
            cleanup: CleanupResult::Complete,
        },
        console: false,
        cleaned: false,
        session_active_unlocked: false,
        observer_failed: false,
        admitted_connect_time_100ns: None,
        display_grant: None,
        placement_grant: None,
        webauthn_pipe: None,
    }
}

pub(crate) fn local_granted() -> Authority {
    // Inert runtime tests need a stable local grant, independent of live WTS
    // state, and the same generation as their local broker fixture.
    let mut authority = granted();
    authority.status.generation = LOCAL_GENERATION;
    authority
}

pub(crate) struct TestControl {
    stop: Handle,
    cleaned: Handle,
}

impl TestControl {
    pub(crate) fn cleaned(&self, timeout_ms: u32) -> bool {
        // SAFETY: this private test control retains its manual-reset event.
        unsafe { WaitForSingleObject(self.cleaned.0, timeout_ms) == WAIT_OBJECT_0 }
    }

    pub(crate) fn reset_cleaned(&self) {
        // SAFETY: reset only the private test event, to detect duplicate signals.
        unsafe { ResetEvent(self.cleaned.0).unwrap() };
    }

    pub(crate) fn stop(&self) {
        // SAFETY: signal only the private test coordinator acknowledgement.
        unsafe { SetEvent(self.stop.0).unwrap() };
    }
}

pub(crate) fn coordinated() -> (Authority, TestControl) {
    // SAFETY: all events are unnamed and owned solely by this test; no run's
    // authority or input is touched. The owner is the actual test process.
    let control = unsafe {
        TestControl {
            stop: Handle(CreateEventW(None, true, false, PCWSTR::null()).unwrap()),
            cleaned: Handle(CreateEventW(None, true, false, PCWSTR::null()).unwrap()),
        }
    };
    let mut authority = granted();
    authority.control = Some(Arc::new(Control {
        // SAFETY: retain read/wait access to the current test process.
        owner: Handle(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                std::process::id(),
            )
            .unwrap()
        }),
        revoke: event(),
        stop: duplicate(&control.stop, SYNCHRONIZATION_SYNCHRONIZE.0),
        requested: event(),
        ready: event(),
        cleaned: duplicate(&control.cleaned, EVENT_MODIFY_STATE.0),
        input_activity: event(),
    }));
    (authority, control)
}

#[test]
fn revoke_precedes_cleanup_and_native_confirmation_never_renews_the_grant() {
    let mut authority = granted();
    assert!(authority.revoke(Reason::ExplicitReturn).unwrap());
    assert!(!authority.allowed());
    assert!(matches!(
        authority.info().cleanup,
        CleanupResult::Pending { .. }
    ));
    assert!(!authority.cleaned);
    authority.cleanup(CleanupResult::Complete).unwrap();
    assert_eq!(
        authority.info().state,
        State::Unavailable,
        "no observer/console fact cannot prove local return"
    );
    assert!(authority.cleaned);
    authority.console = true;
    authority.cleanup(CleanupResult::Complete).unwrap();
    assert_eq!(authority.info().state, State::LocalOnly);
    assert!(!authority.allowed());
    assert!(authority.mark_ready().is_err());
    let revision = authority.info().revision;
    assert!(!authority.revoke(Reason::LocalTakeover).unwrap());
    assert_eq!(authority.info().reason, Some(Reason::ExplicitReturn));
    assert_eq!(authority.info().revision, revision);
}

#[test]
fn a_late_takeover_fact_refines_unavailable_without_regranting() {
    let mut authority = granted();
    authority.revoke(Reason::Unavailable).unwrap();
    let revision = authority.info().revision;
    assert!(!authority.revoke(Reason::LocalTakeover).unwrap());
    assert_eq!(authority.info().reason, Some(Reason::LocalTakeover));
    assert!(authority.info().revision > revision);
    assert!(!authority.allowed());
    assert!(!authority.revoke(Reason::Unavailable).unwrap());
    assert_eq!(authority.info().reason, Some(Reason::LocalTakeover));
}

#[test]
fn coordinated_disconnect_refines_to_local_takeover_or_explicit_return_without_regranting() {
    let (mut takeover, _control) = coordinated();
    assert!(takeover.revoke(Reason::Disconnected).unwrap());
    let rev = takeover.info().revision;
    assert!(!takeover.revoke(Reason::LocalTakeover).unwrap());
    assert_eq!(takeover.info().reason, Some(Reason::LocalTakeover));
    assert!(takeover.info().revision > rev);
    assert!(!takeover.allowed());
    assert!(!takeover.revoke(Reason::Disconnected).unwrap());
    assert_eq!(takeover.info().reason, Some(Reason::LocalTakeover));

    let (mut returned, _control) = coordinated();
    assert!(returned.revoke(Reason::Disconnected).unwrap());
    let rev = returned.info().revision;
    assert!(!returned.revoke(Reason::ExplicitReturn).unwrap());
    assert_eq!(returned.info().reason, Some(Reason::ExplicitReturn));
    assert!(returned.info().revision > rev);
    assert!(!returned.allowed());
}

fn event() -> Handle {
    // SAFETY: creates a private unnamed auto-reset event owned by this test.
    Handle(unsafe { CreateEventW(None, false, false, PCWSTR::null()).unwrap() })
}

fn duplicate(event: &Handle, access: u32) -> Handle {
    let mut handle = HANDLE::default();
    // SAFETY: the source remains live; the duplicate is non-inheritable and
    // receives only the requested rights within this test process.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            event.0,
            GetCurrentProcess(),
            &mut handle,
            access,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
        .unwrap();
    }
    Handle(handle)
}

fn wait_event(event: &Handle) -> WAIT_EVENT {
    // SAFETY: the test retains the owned event throughout this nonblocking wait.
    unsafe { WaitForSingleObject(event.0, 0) }
}

fn startup_claim() -> Handle {
    let claim = event();
    // SAFETY: this private auto-reset event models the coordinator's one grant.
    unsafe { SetEvent(claim.0).unwrap() };
    claim
}

#[test]
fn startup_claim_is_single_use_and_does_not_report_cleanup_on_drop() {
    let cleaned = event();
    let claim = startup_claim();
    startup::consume_claim(&claim).unwrap();
    assert!(startup::consume_claim(&claim).is_err());
    assert_eq!(wait_event(&cleaned), WAIT_TIMEOUT);
}

#[test]
fn failed_claim_does_not_consume_the_actual_grant() {
    let claim = startup_claim();
    let cannot_wait = duplicate(&claim, EVENT_MODIFY_STATE.0);
    let error = startup::consume_claim(&cannot_wait).unwrap_err();
    assert_eq!(
        error.downcast_ref::<windows::core::Error>().unwrap().code(),
        windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    );
    startup::consume_claim(&claim).unwrap();
    assert_eq!(wait_event(&claim), WAIT_TIMEOUT);
}
fn with_activity(input_activity: Handle) -> Authority {
    let mut authority = granted();
    authority.control = Some(Arc::new(Control {
        owner: event(),
        revoke: event(),
        stop: event(),
        requested: event(),
        ready: event(),
        cleaned: event(),
        input_activity,
    }));
    authority
}

#[test]
fn admitted_activity_signals_a_consumable_auto_reset_event() {
    let activity = event();
    let authority = with_activity(duplicate(&activity, EVENT_MODIFY_STATE.0));

    authority.record_user_activity().unwrap();
    authority.record_user_activity().unwrap();
    assert_eq!(wait_event(&activity), WAIT_OBJECT_0);
    assert_eq!(wait_event(&activity), WAIT_TIMEOUT);

    authority.record_user_activity().unwrap();
    assert_eq!(wait_event(&activity), WAIT_OBJECT_0);
    assert_eq!(wait_event(&activity), WAIT_TIMEOUT);
    assert!(authority.allowed());
}

#[test]
fn activity_after_revocation_does_not_signal_the_provider() {
    let activity = event();
    let mut authority = with_activity(duplicate(&activity, EVENT_MODIFY_STATE.0));
    authority.record_user_activity().unwrap();
    assert_eq!(wait_event(&activity), WAIT_OBJECT_0);

    authority.revoke(Reason::ExplicitReturn).unwrap();
    authority.record_user_activity().unwrap();
    assert_eq!(wait_event(&activity), WAIT_TIMEOUT);
    assert_eq!(
        wait_event(&authority.control.as_ref().unwrap().requested),
        WAIT_OBJECT_0
    );
    assert!(!authority.allowed());
}

#[test]
fn activity_notification_preserves_native_access_denied() {
    let activity = event();
    let authority = with_activity(duplicate(&activity, SYNCHRONIZATION_SYNCHRONIZE.0));

    let error = authority.record_user_activity().unwrap_err();
    let native = error.downcast_ref::<windows::core::Error>().unwrap();
    assert_eq!(
        native.code(),
        windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    );
    assert_eq!(wait_event(&activity), WAIT_TIMEOUT);
}

fn snapshot(
    state: ConnectionState,
    lock: LockState,
    console_session_id: Option<u32>,
    connect_time_100ns: i64,
) -> anyremote_windows_session::SessionSnapshot {
    anyremote_windows_session::SessionSnapshot {
        session_id: 2,
        state,
        lock,
        console_session_id,
        logon_time_100ns: 100,
        connect_time_100ns,
        disconnect_time_100ns: 0,
        protocol: if console_session_id == Some(2) { 0 } else { 2 },
    }
}

#[test]
fn direct_desktop_requests_clean_restart_after_rdp_or_lock_recovers_active_unlocked() {
    use anyremote_windows_session::SessionCauses;

    // Case 1: Console -> RDP transition (coalesced console_disconnect + remote_connect).
    let mut authority = granted();
    authority.console = true;
    authority.session_active_unlocked = true;
    authority.placement_grant = Some(PlacementGrant {
        session: SessionIdentity {
            session_id: 2,
            user_sid: "S-1-5-21-1".into(),
            authentication_id: 1,
            logon_time_100ns: 100,
        },
        connect_time_100ns: 200,
        console: true,
        retired: false,
    });
    let rdp_change = SessionChange {
        revision: 2,
        snapshot: snapshot(ConnectionState::Active, LockState::Unlocked, Some(3), 300),
        causes: SessionCauses {
            console_disconnect: true,
            remote_connect: true,
            console_changed: true,
            ..Default::default()
        },
    };
    let reason = authority
        .apply_observation(&rdp_change)
        .expect("RDP switch must revoke current authority epoch");
    assert_eq!(reason, Reason::Disconnected);
    assert!(authority.placement_grant.as_ref().unwrap().retired);
    assert!(authority.revoke(reason).unwrap());
    assert!(!authority.allowed());
    assert!(
        !authority.should_restart_direct_session(),
        "must finish terminal cleanup before restarting"
    );
    authority.cleanup(CleanupResult::Complete).unwrap();
    assert!(authority.should_restart_direct_session());

    // Case 2: Lock -> stay locked -> unlock.
    let mut locked = granted();
    locked.session_active_unlocked = true;
    let lock_change = SessionChange {
        revision: 2,
        snapshot: snapshot(ConnectionState::Active, LockState::Locked, Some(2), 200),
        causes: SessionCauses {
            lock: true,
            ..Default::default()
        },
    };
    let reason = locked.apply_observation(&lock_change).unwrap();
    assert_eq!(reason, Reason::Locked);
    locked.revoke(reason).unwrap();
    locked.cleanup(CleanupResult::Complete).unwrap();
    assert!(
        !locked.should_restart_direct_session(),
        "must stay alive reporting Locked while session remains locked"
    );
    let unlock_change = SessionChange {
        revision: 3,
        snapshot: snapshot(ConnectionState::Active, LockState::Unlocked, Some(2), 200),
        causes: SessionCauses {
            unlock: true,
            ..Default::default()
        },
    };
    assert_eq!(locked.apply_observation(&unlock_change), None);
    assert!(locked.should_restart_direct_session());

    // Case 3: RDP -> Console in shared DirectDesktop vs coordinated ExclusiveVirtual.
    let back_to_console = SessionChange {
        revision: 4,
        snapshot: snapshot(ConnectionState::Active, LockState::Unlocked, Some(2), 400),
        causes: SessionCauses {
            remote_disconnect: true,
            console_connect: true,
            console_changed: true,
            local_takeover: true,
            ..Default::default()
        },
    };
    let mut direct = granted();
    assert_eq!(
        direct.apply_observation(&back_to_console),
        Some(Reason::Disconnected)
    );
    direct.revoke(Reason::Disconnected).unwrap();
    direct.cleanup(CleanupResult::Complete).unwrap();
    assert!(direct.should_restart_direct_session());

    let (mut exclusive, _control) = coordinated();
    assert_eq!(
        exclusive.apply_observation(&back_to_console),
        Some(Reason::LocalTakeover)
    );
    exclusive.revoke(Reason::LocalTakeover).unwrap();
    exclusive.cleanup(CleanupResult::Complete).unwrap();
    assert!(
        !exclusive.should_restart_direct_session(),
        "coordinated exclusive sessions must never self-restart"
    );

    // Case 4: ExplicitReturn and Logoff never trigger direct restart.
    for terminal in [Reason::ExplicitReturn, Reason::Logoff] {
        let mut auth = granted();
        auth.session_active_unlocked = true;
        auth.revoke(terminal).unwrap();
        auth.cleanup(CleanupResult::Complete).unwrap();
        assert!(!auth.should_restart_direct_session());
    }
}
