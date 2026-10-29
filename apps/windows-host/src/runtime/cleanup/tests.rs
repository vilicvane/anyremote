use super::*;

fn pending() -> CleanupResult {
    CleanupResult::Pending {
        error: Runtime::failure(ErrorCode::CleanupPending, "capture remains active"),
    }
}

#[test]
fn unrelated_wakes_do_not_retry_pending_cleanup() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, true);
    assert!(recovery.due(start, 7, true, false));
    recovery.pending(start, pending());
    assert!(!recovery.due(start + Duration::from_millis(1), 7, true, false));
    assert!(recovery.due(start + Duration::from_millis(10), 7, true, false));
}

#[test]
fn capture_events_and_explicit_retries_cannot_renew_the_cleanup_budget() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, true);
    recovery.pending(start, pending());
    let late = start + Duration::from_millis(995);
    assert!(recovery.due(late, 8, true, false));
    recovery.pending(late, pending());
    assert_eq!(recovery.next(), Some(start + RETRY_BUDGET));

    let end = start + RETRY_BUDGET;
    assert!(recovery.due(end, 8, true, false));
    recovery.pending(end, pending());
    assert_eq!(recovery.next(), None);
    assert!(!recovery.due(end + Duration::from_secs(10), 8, true, false));

    // A later event or a new attach can observe release, without starting polling again.
    assert!(recovery.due(end + Duration::from_secs(10), 9, true, false));
    recovery.pending(end + Duration::from_secs(10), pending());
    assert_eq!(recovery.next(), None);
    assert!(recovery.due(end + Duration::from_secs(11), 9, true, true));
    recovery.pending(end + Duration::from_secs(11), pending());
    assert_eq!(recovery.next(), None);
}

#[test]
fn late_text_completion_wakes_cleanup_without_a_window_event() {
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(4, start, 7, false);
    recovery.pending(start + RETRY_BUDGET, pending());
    assert_eq!(recovery.next(), None);
    assert!(!recovery.due(start + Duration::from_secs(2), 7, false, false));
    assert!(recovery.due(start + Duration::from_secs(3), 7, true, false));
}

#[test]
fn rejected_reclaims_and_disconnect_preserve_cleanup_owner_and_expired_budget() {
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("old controller".into()).unwrap();
    let next_connection = state.connect("waiting controller".into()).unwrap();
    let attachment = state
        .attach(connection, ViewTarget::Desktop { display_id: 1 })
        .unwrap()
        .id;
    let next_attachment = state
        .attach(next_connection, ViewTarget::Desktop { display_id: 1 })
        .unwrap()
        .id;
    state.claim_control(connection, attachment).unwrap();
    state.begin_release(attachment).unwrap();
    let start = Instant::now();
    let mut recovery = CleanupRecovery::new(attachment, start, 7, true);
    recovery.pending(start + RETRY_BUDGET, pending());

    for seconds in 2..5 {
        assert!(state.claim_control(connection, attachment).is_err());
        assert!(
            state
                .claim_control(next_connection, next_attachment)
                .is_err()
        );
        assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
        let now = start + Duration::from_secs(seconds);
        assert!(!recovery.due(now, 7, true, false));
        assert!(recovery.due(now, 7, true, true));
        recovery.pending(now, pending());
        assert_eq!(recovery.next(), None);
    }

    assert_eq!(state.disconnect(connection), Some(attachment));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(
        state
            .claim_control(next_connection, next_attachment)
            .is_err()
    );
    assert!(matches!(
        recover_lease(&mut state, attachment, pending(), || Ok(())),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    state
        .claim_control(next_connection, next_attachment)
        .unwrap();
}

fn releasing() -> (SessionState, u64) {
    let mut state = SessionState::new(1).unwrap();
    let connection = state.connect("test".into()).unwrap();
    let attachment = state
        .attach(
            connection,
            ViewTarget::Window {
                app_id: 1,
                window_id: 2,
            },
        )
        .unwrap();
    state.claim_control(connection, attachment.id).unwrap();
    state.detach(connection, attachment.id).unwrap();
    state.disconnect(connection);
    (state, attachment.id)
}

#[test]
fn detached_recovery_requires_both_native_and_text_cleanup() {
    let (mut state, attachment) = releasing();
    let result = recover_lease(&mut state, attachment, CleanupResult::Complete, || {
        anyhow::bail!("retained capture has not ended")
    });
    assert!(matches!(result, CleanupResult::Pending { .. }));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, pending(), || Ok(())),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Available);
}

#[test]
fn stale_cleanup_cannot_confirm_another_lease_or_complete_twice() {
    let (mut state, attachment) = releasing();
    assert!(matches!(
        recover_lease(&mut state, attachment + 1, CleanupResult::Complete, || Ok(
            ()
        )),
        CleanupResult::Pending { .. }
    ));
    assert_eq!(state.snapshot().lease, LeaseState::Releasing { attachment });
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Complete
    ));
    assert!(matches!(
        recover_lease(&mut state, attachment, CleanupResult::Complete, || Ok(())),
        CleanupResult::Pending { .. }
    ));
}
