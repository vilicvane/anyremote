use super::*;
use windows::Win32::Foundation::{
    DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, ERROR_ACCESS_DENIED, WAIT_EVENT, WAIT_TIMEOUT,
};

fn granted() -> Authority {
    Authority {
        observer: None,
        control: None,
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
    }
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
fn startup_error_confirms_no_input_only_while_the_guard_is_armed() {
    fn fail_before_network(cleaned: &Handle, claim: &Handle) -> Result<()> {
        let _startup = StartupCleanup::claim(duplicate(cleaned, EVENT_MODIFY_STATE.0), claim)?;
        anyhow::bail!("identity initialization failed")
    }

    let cleaned = event();
    assert!(fail_before_network(&cleaned, &startup_claim()).is_err());
    assert_eq!(wait_event(&cleaned), WAIT_OBJECT_0);
    assert_eq!(wait_event(&cleaned), WAIT_TIMEOUT);
}

#[test]
fn network_handoff_prevents_startup_guard_from_claiming_cleanup() {
    fn fail_after_handoff(cleaned: &Handle, claim: &Handle) -> Result<()> {
        let mut startup = StartupCleanup::claim(duplicate(cleaned, EVENT_MODIFY_STATE.0), claim)?;
        startup.disarm();
        anyhow::bail!("network service failed")
    }

    let cleaned = event();
    assert!(fail_after_handoff(&cleaned, &startup_claim()).is_err());
    assert_eq!(wait_event(&cleaned), WAIT_TIMEOUT);
}

#[test]
fn duplicate_host_cannot_report_cleanup_after_the_first_hands_off() {
    let cleaned = event();
    let claim = startup_claim();
    let mut first =
        StartupCleanup::claim(duplicate(&cleaned, EVENT_MODIFY_STATE.0), &claim).unwrap();
    first.disarm();
    drop(first);

    let duplicate = StartupCleanup::claim(duplicate(&cleaned, EVENT_MODIFY_STATE.0), &claim);
    assert!(duplicate.is_err());
    drop(duplicate);
    assert_eq!(wait_event(&cleaned), WAIT_TIMEOUT);
}

#[test]
fn failed_claim_does_not_arm_cleanup_or_consume_the_actual_grant() {
    let cleaned = event();
    let claim = startup_claim();
    let cannot_wait = duplicate(&claim, EVENT_MODIFY_STATE.0);
    let failed = StartupCleanup::claim(duplicate(&cleaned, EVENT_MODIFY_STATE.0), &cannot_wait);
    let error = failed.err().expect("a claim needs synchronization access");
    assert_eq!(
        error.downcast_ref::<windows::core::Error>().unwrap().code(),
        windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    );
    assert_eq!(wait_event(&cleaned), WAIT_TIMEOUT);

    let valid = StartupCleanup::claim(duplicate(&cleaned, EVENT_MODIFY_STATE.0), &claim).unwrap();
    drop(valid);
    assert_eq!(wait_event(&cleaned), WAIT_OBJECT_0);
}

fn with_activity(input_activity: Handle) -> Authority {
    let mut authority = granted();
    authority.control = Some(Control {
        owner: event(),
        revoke: event(),
        stop: event(),
        requested: event(),
        ready: event(),
        cleaned: event(),
        input_activity,
    });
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
