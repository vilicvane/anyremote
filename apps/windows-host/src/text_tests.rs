use super::*;

fn id(value: u64) -> RequestId {
    RequestId::new(value).unwrap()
}

#[test]
fn configured_app_text_service_never_opens_an_unproven_desktop_target() {
    let mut host = TextHost::new(Some(PathBuf::from("unused-app-tip.dll")));
    for window_id in [11, 12] {
        let denied = host
            .command(
                7,
                1,
                id(2),
                &TextCommand::OpenDesktop {
                    window_id,
                    mapping_id: 3,
                    input_revision: 4,
                },
            )
            .unwrap_err();
        assert_eq!(denied.kind, FailureKind::Unavailable);
        assert!(host.owner().is_none());
        assert!(host.event().is_none());
    }
}

fn active() -> Lifecycle {
    let mut state = Lifecycle::opening(id(1));
    let ready = state.receive(Event::Ready {
        context: Context::default(),
        geometry: None,
    });
    assert_eq!(ready.replies.len(), 1);
    assert!(ready.replies[0].outcome.as_ref().unwrap().accepted);
    assert!(state.pending.is_none());
    state
}

fn completed(request: u64, kind: FailureKind) -> Event {
    Event::Completed {
        request,
        reply: Reply::rejected(failure(kind, "fixture"), Context::default()),
        geometry: None,
    }
}

#[test]
fn unavailable_open_preserves_physical_input_only_after_native_cleanup() {
    for cleanup in [Cleanup::Complete, Cleanup::Pending] {
        let mut state = Lifecycle::opening(id(7));
        let unavailable = state.receive(Event::Failed {
            failure: failure(FailureKind::Unavailable, "profile disabled"),
            detail: String::new(),
        });
        assert!(state.closing);
        assert!(!unavailable.revoke && unavailable.replies.is_empty());
        let closed = state.receive(Event::Closed { cleanup });
        assert_eq!(closed.revoke, cleanup == Cleanup::Pending);
        assert_eq!(closed.released, cleanup == Cleanup::Complete);
        let [reply] = &closed.replies[..] else {
            panic!("expected one Open reply")
        };
        assert_eq!(reply.request, id(7));
        assert_eq!(
            reply.outcome.as_ref().unwrap_err().kind,
            FailureKind::Unavailable
        );
        assert_eq!(reply.cleanup, closed.cleanup);
    }
}

#[test]
fn uncertain_terminal_reply_retires_immediately_and_never_publishes_context() {
    for kind in [FailureKind::OutcomeUnknown, FailureKind::CleanupPending] {
        let mut state = active();
        state.pending = Some(Pending::Operation(id(2)));
        let result = state.receive(completed(2, kind));
        assert!(result.revoke);
        assert!(result.context.is_none());
        assert!(!result.released);
        assert!(state.closing);
        assert_eq!(state.failed.as_ref().unwrap().kind, kind);
        assert!(state.pending.is_none());
        assert_eq!(result.replies.len(), 1);
        let reply = result.replies[0].outcome.as_ref().unwrap();
        assert_eq!(reply.failure.as_ref().unwrap().kind, kind);
        assert!(matches!(
            result.replies[0].cleanup,
            Some(CleanupResult::Pending { .. })
        ));
        assert_eq!(
            state.begin_close(id(3)).unwrap_err().kind,
            FailureKind::CleanupPending
        );
        // A repeated completion cannot become a second terminal reply or a replay.
        assert!(state.receive(completed(2, kind)).replies.is_empty());
    }
}

#[test]
fn failed_then_complete_in_one_drain_preserves_keyboard_revocation_edge() {
    let mut state = active();
    state.pending = Some(Pending::Operation(id(2)));
    let identity = Attachment {
        id: 3,
        connection_id: 1,
        target: anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    };
    let mut poll = Poll::default();
    poll.observe(
        &identity,
        &state.receive(completed(2, FailureKind::OutcomeUnknown)),
    );
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    assert!(closed.released);
    assert!(closed.replies.is_empty());
    poll.observe(&identity, &closed);
    assert_eq!(poll.released, Some(identity.clone()));
    assert_eq!(poll.revoke_control, Some(identity));
}

#[test]
fn rejected_known_operation_keeps_lease_and_late_request_cannot_consume_pending() {
    let mut state = active();
    state.pending = Some(Pending::Operation(id(3)));
    let stale = state.receive(completed(2, FailureKind::OutcomeUnknown));
    assert!(stale.replies.is_empty());
    assert!(!stale.revoke);
    assert_eq!(state.pending.as_ref().unwrap().id(), id(3));
    let result = state.receive(completed(3, FailureKind::Busy));
    assert_eq!(result.replies.len(), 1);
    assert!(!result.revoke);
    assert!(!state.closing);
    assert!(state.failed.is_none());
}

#[test]
fn close_during_execution_keeps_actual_outcome_and_confirms_cleanup_separately() {
    let mut state = active();
    state.pending = Some(Pending::Operation(id(2)));
    state.begin_close(id(3)).unwrap();
    let completed = state.receive(Event::Completed {
        request: 2,
        reply: Reply::default(),
        geometry: None,
    });
    assert_eq!(completed.replies[0].request, id(2));
    assert!(completed.replies[0].outcome.as_ref().unwrap().accepted);
    assert!(completed.context.is_none());
    assert!(completed.cleanup.is_none());
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    assert!(closed.released);
    assert_eq!(closed.replies.len(), 1);
    assert_eq!(closed.replies[0].request, id(3));
    assert!(matches!(
        closed.replies[0].cleanup,
        Some(CleanupResult::Complete)
    ));
}

#[test]
fn missing_edit_result_remains_unknown_even_when_cleanup_is_confirmed() {
    let mut state = active();
    state.pending = Some(Pending::Operation(id(2)));
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    assert!(closed.released && closed.revoke);
    assert_eq!(
        closed.replies[0].outcome.as_ref().unwrap_err().kind,
        FailureKind::OutcomeUnknown
    );
    assert!(matches!(
        closed.replies[0].cleanup,
        Some(CleanupResult::Complete)
    ));
}

#[test]
fn unconfirmed_cleanup_blocks_new_close_until_native_proof_arrives() {
    let mut state = active();
    state.pending = Some(Pending::Operation(id(2)));
    state.begin_close(id(3)).unwrap();
    let pending = state.receive(Event::Closed {
        cleanup: Cleanup::Pending,
    });
    assert!(!pending.released);
    assert!(pending.revoke);
    assert_eq!(pending.replies.len(), 2);
    assert_eq!(
        pending.replies[0].outcome.as_ref().unwrap_err().kind,
        FailureKind::OutcomeUnknown
    );
    assert_eq!(
        pending.replies[1].outcome.as_ref().unwrap_err().kind,
        FailureKind::CleanupPending
    );
    assert_eq!(
        state.begin_close(id(4)).unwrap_err().kind,
        FailureKind::CleanupPending
    );
    // No HWND-validity shortcut exists in this state machine. A later native
    // process-exit/cleanup proof may release it, without duplicating replies.
    let complete = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    assert!(complete.released);
    assert!(complete.replies.is_empty());
}

#[test]
fn revoked_open_never_publishes_late_ready_context() {
    let mut state = Lifecycle::opening(id(1));
    state.begin_close(id(2)).unwrap();
    let ready = state.receive(Event::Ready {
        context: Context::default(),
        geometry: None,
    });
    assert_eq!(ready.replies.len(), 1);
    assert_eq!(
        ready.replies[0].outcome.as_ref().unwrap_err().kind,
        FailureKind::Cancelled
    );
    assert!(ready.context.is_none());
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    assert!(closed.released);
    assert_eq!(closed.replies[0].request, id(2));
}

#[test]
fn synchronous_native_errors_preserve_hresult_and_admission_classification() {
    use anyremote_windows_text::Error;
    let code = windows::core::HRESULT(0x80070005u32 as i32);
    let native = native_failure(Error::Native {
        operation: "fixture",
        source: windows::core::Error::from_hresult(code),
    });
    assert_eq!(
        native.kind,
        FailureKind::Native {
            hresult: Some(code.0)
        }
    );
    assert_eq!(native_failure(Error::QueueFull).kind, FailureKind::Busy);
    assert_eq!(
        native_failure(Error::InvalidRequest(anyremote_text::Error::InvalidUtf16)).kind,
        FailureKind::InvalidRequest
    );
    assert_eq!(
        native_failure(Error::InvalidTarget("fixture".into())).kind,
        FailureKind::InvalidRequest
    );
    let control = anyremote_windows_control::Error::Native {
        operation: "snapshot",
        source: windows::core::Error::from_hresult(code),
    };
    assert_eq!(
        platform_failure(anyhow::Error::new(control).context("snapshot admission")).kind,
        FailureKind::Native {
            hresult: Some(code.0)
        }
    );
    assert_eq!(
        control_failure(anyremote_windows_control::Error::ControllerBusy).kind,
        FailureKind::Busy
    );
}

#[test]
fn unsolicited_native_failure_preserves_diagnostic_and_same_drain_revocation() {
    let mut state = active();
    let identity = Attachment {
        id: 3,
        connection_id: 1,
        target: anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    };
    let error = failure(
        FailureKind::Native {
            hresult: Some(0x80004005u32 as i32),
        },
        "detach lease=42 composition=7 profile restoration failed",
    );
    let failed = state.receive(Event::Failed {
        detail: error.message.clone(),
        failure: error,
    });
    assert!(failed.replies.is_empty());
    let CleanupResult::Pending { error } = failed.cleanup.as_ref().unwrap() else {
        panic!("cleanup must remain pending")
    };
    assert_eq!(error.code, ErrorCode::CleanupPending);
    assert!(error.message.contains("0x80004005"));
    assert!(error.message.contains("lease=42 composition=7"));
    assert_eq!(state.cleanup(), *failed.cleanup.as_ref().unwrap());
    let mut poll = Poll::default();
    poll.observe(&identity, &failed);
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Complete,
    });
    poll.observe(&identity, &closed);
    assert_eq!(poll.released, Some(identity.clone()));
    assert_eq!(poll.revoke_control, Some(identity));
    assert!(closed.replies.is_empty());
}

#[test]
fn failed_cleanup_bounds_multibyte_diagnostics_and_retains_native_identity() {
    let mut state = active();
    let error = failure(
        FailureKind::Native {
            hresult: Some(0x80070005u32 as i32),
        },
        format!("lease=42 {}", "原生失败".repeat(1000)),
    );
    let failed = state.receive(Event::Failed {
        detail: error.message.clone(),
        failure: error,
    });
    let CleanupResult::Pending { error } = failed.cleanup.as_ref().unwrap() else {
        panic!("cleanup must remain pending")
    };
    assert!(error.message.len() <= 4096);
    assert!(error.message.len() >= 4093);
    assert!(
        error
            .message
            .starts_with("native text failure (0x80070005): lease=42")
    );
    assert_eq!(error.code, ErrorCode::CleanupPending);
    let closed = state.receive(Event::Closed {
        cleanup: Cleanup::Pending,
    });
    assert_eq!(closed.cleanup, failed.cleanup);
}

#[test]
fn idle_focus_lost_marks_focus_lost_only_while_active_edit_or_pending_cleanup_does_not() {
    let identity = Attachment {
        id: 3,
        connection_id: 1,
        target: anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    };

    let mut idle = active();
    let lost = idle.receive(Event::Failed {
        failure: failure(FailureKind::FocusLost, "sibling took foreground"),
        detail: String::new(),
    });
    assert!(lost.revoke);
    assert!(lost.focus_lost_only);

    let mut poll = Poll::default();
    poll.observe(&identity, &lost);
    assert_eq!(poll.revoke_control, Some(identity.clone()));
    assert!(poll.revoke_focus_lost_only);

    let mut editing = active();
    editing.pending = Some(Pending::Operation(id(9)));
    let edit_lost = editing.receive(Event::Failed {
        failure: failure(FailureKind::FocusLost, "focus changed during apply"),
        detail: String::new(),
    });
    assert!(edit_lost.revoke);
    assert!(!edit_lost.focus_lost_only);

    let mut edit_poll = Poll::default();
    edit_poll.observe(&identity, &edit_lost);
    assert_eq!(edit_poll.revoke_control, Some(identity.clone()));
    assert!(!edit_poll.revoke_focus_lost_only);

    let mut pending_close = active();
    let closed_pending = pending_close.receive(Event::Closed {
        cleanup: Cleanup::Pending,
    });
    assert!(closed_pending.revoke);
    assert!(!closed_pending.focus_lost_only);

    poll.observe(&identity, &closed_pending);
    assert!(!poll.revoke_focus_lost_only);
}

#[test]
fn observed_revisions_deduplicates_unrelated_desktop_events_and_tracks_target_changes() {
    use anyremote_windows_control::WindowTracker;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        },
        core::w,
    };

    struct HiddenWindow(windows::Win32::Foundation::HWND);
    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window owned by this test.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    // SAFETY: private hidden STATIC window with no visibility or activation.
    let window = HiddenWindow(unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let mut base = loop {
        match target.snapshot() {
            Ok(snap) => break snap,
            Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
            Err(err) => panic!("unexpected snapshot error: {err:?}"),
        }
    };

    let initial = observed_revisions(&base);
    // Unrelated desktop events only advance global tracker `revision`, never
    // the target window's own `(input, position, layout)` tuple.
    let mut unrelated = base.clone();
    unrelated.revision += 5;
    assert_eq!(observed_revisions(&unrelated), initial);

    base.input_revision += 1;
    assert_ne!(observed_revisions(&base), initial);

    let after_input = observed_revisions(&base);
    base.position_revision += 1;
    assert_ne!(observed_revisions(&base), after_input);

    let after_pos = observed_revisions(&base);
    base.layout_revision += 1;
    assert_ne!(observed_revisions(&base), after_pos);
}

#[test]
fn geometry_matches_allows_input_revision_advance_while_gating_geometry_changes() {
    use anyremote_windows_control::WindowTracker;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        },
        core::w,
    };

    struct HiddenWindow(windows::Win32::Foundation::HWND);
    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            // SAFETY: destroys the private hidden window owned by this test.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    // SAFETY: private hidden STATIC window with no visibility or activation.
    let window = HiddenWindow(unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(window.0).unwrap();
    let base = loop {
        match target.snapshot() {
            Ok(snap) => break snap,
            Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
            Err(err) => panic!("unexpected snapshot error: {err:?}"),
        }
    };

    // Focus/caret/title WinEvents bump `input_revision` without moving bounds
    // or DPI: `observed_revisions` notices the change to trigger refresh, yet
    // `geometry_matches` keeps the observed caret intact.
    let mut input_only = base.clone();
    input_only.input_revision += 2;
    assert_ne!(observed_revisions(&base), observed_revisions(&input_only));
    assert!(geometry_matches(&base, &input_only));

    let mut pos_changed = base.clone();
    pos_changed.position_revision += 1;
    assert!(!geometry_matches(&base, &pos_changed));

    let mut layout_changed = base.clone();
    layout_changed.layout_revision += 1;
    assert!(!geometry_matches(&base, &layout_changed));

    let mut client_changed = base.clone();
    client_changed.client.bottom += 4;
    assert!(!geometry_matches(&base, &client_changed));

    let mut dpi_changed = base.clone();
    dpi_changed.dpi = base.dpi.saturating_add(24);
    assert!(!geometry_matches(&base, &dpi_changed));
}
