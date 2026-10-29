use super::*;
use anyremote_windows_session::SessionCauses;

fn release(op_id: u64) -> HostFrame {
    HostFrame::Operation {
        op_id,
        command: Mutation::Release {
            binding_id: 1,
            mode: ReleaseMode::RetireBinding,
        },
    }
}

#[test]
fn priority_revocation_preserves_the_single_original_operation() {
    let mut inbox = Mailbox {
        next_op: 1,
        ..Default::default()
    };
    inbox.receive(release(1)).unwrap();
    inbox
        .receive(HostFrame::Revoke {
            scope: RevokeScope::Run {},
            reason: RevokeReason::ClientDisconnected,
        })
        .unwrap();
    assert!(inbox.revoked);
    assert!(inbox.busy);
    assert_eq!(inbox.operation.as_ref().unwrap().0, 1);
    assert!(inbox.receive(release(2)).is_err());
    // The actor can still produce the one rejected completion for operation 1.
    assert_eq!(inbox.operation.take().unwrap().0, 1);
    inbox.busy = false;
    assert!(inbox.receive(release(2)).is_err());
}

#[test]
fn ordered_operations_cannot_overwrite_an_inflight_request_or_replay_it() {
    let mut inbox = Mailbox {
        next_op: 1,
        ..Default::default()
    };
    inbox.receive(release(1)).unwrap();
    assert!(inbox.receive(release(2)).is_err());
    assert_eq!(inbox.operation.take().unwrap().0, 1);
    // Removing from the slot does not reopen admission during native execution.
    assert!(inbox.receive(release(2)).is_err());
    inbox.busy = false;
    assert!(inbox.receive(release(1)).is_err());
    inbox.receive(release(2)).unwrap();
}

#[test]
fn cleanup_events_do_not_slide_the_fallback_deadline() {
    let start = Instant::now();
    let mut recovery = Recovery::new(start, 4);
    assert!(!recovery.due(start, 4, false));
    assert!(recovery.due(start + Duration::from_millis(2), 5, false));
    recovery.pending(start + Duration::from_millis(2));
    assert_eq!(recovery.started, start);
    recovery.pending(start + RETRY_BUDGET);
    assert!(recovery.next.is_none());
    assert!(!recovery.due(start + RETRY_BUDGET, 5, false));
    // Real callback/message events continue recovery after the fallback expires.
    assert!(recovery.due(start + RETRY_BUDGET, 5, true));
    recovery.pending(start + RETRY_BUDGET + Duration::from_millis(1));
    assert!(recovery.next.is_none());
}

#[test]
fn desktop_revision_wakes_cleanup_after_the_fallback_budget_without_messages() {
    let start = Instant::now();
    let mut recovery = Recovery::new(start, 41);
    recovery.pending(start + RETRY_BUDGET);
    let returned = start + RETRY_BUDGET + Duration::from_secs(5);
    assert!(recovery.next.is_none());
    assert!(!recovery.due(returned, 41, false));
    // WindowTracker observes EVENT_SYSTEM_DESKTOPSWITCH on its own thread,
    // increments its revision and signals the event the revoked actor still
    // waits on. The actor need not receive a window message or a client retry.
    assert!(recovery.due(returned, 42, false));
    recovery.pending(returned);
    assert_eq!(recovery.started, start);
    assert!(recovery.next.is_none());
    assert!(!recovery.due(returned, 42, false));
}

#[test]
fn tracked_monitor_facts_are_physical_under_unaware_and_per_monitor_callers() {
    use windows::Win32::UI::HiDpi::{
        AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_UNAWARE,
        GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext,
    };

    struct Restore(DPI_AWARENESS_CONTEXT);
    impl Restore {
        fn enter(context: DPI_AWARENESS_CONTEXT) -> Self {
            // SAFETY: This test changes only its dedicated thread's context.
            let previous = unsafe { SetThreadDpiAwarenessContext(context) };
            assert!(!previous.0.is_null());
            Self(previous)
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: Restore on the same dedicated thread, also on assertion unwind.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
    fn is_current(context: DPI_AWARENESS_CONTEXT) -> bool {
        // SAFETY: Read-only comparison of the calling thread's effective context.
        unsafe { AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), context).as_bool() }
    }
    fn read_facts() -> Vec<MonitorFacts> {
        // This creates only the tracker's invisible notice window. It never
        // creates an input controller, changes foreground, or injects input.
        let mut tracker = DisplayTracker::new().unwrap();
        tracker
            .refresh()
            .unwrap()
            .into_iter()
            .map(|display| facts(&display.snapshot().unwrap()))
            .collect()
    }

    thread::spawn(|| {
        // SAFETY: Save this dedicated thread's borrowed DPI context before changes.
        let original = unsafe { GetThreadDpiAwarenessContext() };
        let unaware = {
            let _restore = Restore::enter(DPI_AWARENESS_CONTEXT_UNAWARE);
            let observed = read_facts();
            assert!(is_current(DPI_AWARENESS_CONTEXT_UNAWARE));
            observed
        };
        assert!(is_current(original));
        let per_monitor = {
            let _restore = Restore::enter(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let observed = read_facts();
            assert!(is_current(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2));
            observed
        };
        assert!(is_current(original));
        assert!(!unaware.is_empty(), "native DPI comparison needs a monitor");
        assert_eq!(unaware, per_monitor);
    })
    .join()
    .expect("read-only DPI comparison thread panicked");
}

fn baseline() -> SessionSnapshot {
    SessionSnapshot {
        session_id: 1,
        state: ConnectionState::Active,
        lock: LockState::Unlocked,
        console_session_id: Some(1),
        logon_time_100ns: 10,
        connect_time_100ns: 20,
        disconnect_time_100ns: 0,
        protocol: 0,
    }
}

#[test]
fn coalesced_lock_unlock_still_revokes_the_original_grant() {
    let before = baseline();
    let mut change = SessionChange {
        revision: 2,
        snapshot: before.clone(),
        causes: SessionCauses::default(),
    };
    assert!(!session_invalidated(&before, &change));
    change.causes.lock = true;
    change.causes.unlock = true;
    assert!(session_invalidated(&before, &change));
    change.causes = SessionCauses::default();
    change.snapshot.connect_time_100ns += 1;
    assert!(session_invalidated(&before, &change));
}

#[test]
fn partial_insertion_keeps_native_cause_and_exact_repeat_prefix() {
    let error = ControlError {
        cause: ControlFailure::Keyboard(anyremote_input::ReceiveError {
            cause: ReceiveFailure::PartialInsertion {
                expected: 4,
                inserted: 2,
            },
            cleanup: None,
        }),
        cleanup: None,
    };
    let failure = control_failure(&error);
    assert_eq!(
        failure.partial_repeat,
        Some(PartialRepeat {
            requested: 4,
            inserted: 2
        })
    );
    assert!(failure.message.contains("2/4"));
}

#[test]
fn last_sender_drop_wakes_and_irreversibly_revokes_without_native_input() {
    // SAFETY: Test-owned unnamed synchronization event, without desktop access.
    let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
    let shared = Arc::new(Shared {
        state: Mutex::new(Mailbox {
            next_op: 1,
            senders: 1,
            ..Default::default()
        }),
        // SAFETY: Take the uniquely owned handle from CreateEventW.
        event: unsafe { OwnedHandle::from_raw_handle(event.0) },
    });
    let first = ActorSender(shared.clone());
    let second = first.clone();
    drop(first);
    assert!(!shared.state.lock().unwrap().revoked);
    drop(second);
    assert!(shared.state.lock().unwrap().revoked);
    assert_eq!(
        // SAFETY: The test retains the original event while checking the wake.
        unsafe { WaitForSingleObject(shared.handle(), 0) },
        windows::Win32::Foundation::WAIT_OBJECT_0
    );
    assert!(shared.state.lock().unwrap().receive(release(1)).is_err());
}
