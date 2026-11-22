//! Selection lifetime guards use real Runtime dispatch and hidden owned HWNDs.
//! The TSF completion and desktop observer are test substitutes; no input,
//! visible window, real desktop switch or native mode write is performed.
use super::*;

#[test]
fn disconnect_cancels_selection_before_late_text_completion() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::disconnect_cancels_selection_before_late_text_completion"
    )) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(610, 2).unwrap();
    assert!(fixture.host.view_selection_deadline().is_some());
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    assert!(fixture.host.text.owner().is_none());
    let waiting = fixture.drain();
    assert!(selections(&waiting).is_empty() && errors(&waiting, 610).is_empty());

    fixture.host.message(Message::Disconnect {
        connection: fixture.connection,
    });
    assert!(fixture.host.view_selection_deadline().is_none());
    assert!(!fixture.host.clients.contains_key(&fixture.connection));
    assert!(fixture.host.active.is_none());
    assert!(fixture.host.parallel.parked.is_empty());
    assert!(fixture.host.state.snapshot().attachments.is_empty());
    // The test adapter's exact-owner revoke/cleanup observation remains Pending
    // across retirement. Disconnect ends only the selection intent; the joint
    // input lease still waits for the separately supplied terminal evidence.
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    let disconnected = fixture.drain();
    assert!(selections(&disconnected).is_empty());

    fixture.complete();
    assert_eq!(fixture.host.poll_cleanup(true), CleanupResult::Complete);
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    assert!(fixture.host.state.snapshot().selected_attachment.is_none());
    assert!(fixture.host.active.is_none());
    assert!(selections(&fixture.drain()).is_empty());
    for target in &fixture.targets {
        let current = target.snapshot().unwrap();
        assert!(!current.visible && !current.foreground);
    }
}

#[test]
fn authority_revocation_fails_selection_once_and_never_replays_it() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::authority_revocation_fails_selection_once_and_never_replays_it"
    )) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(611, 2).unwrap();
    fixture.drain();
    let original_revision = fixture.host.authority.info().revision;
    // This fixture has a local synthetic grant, not a coordinator handle.
    // Exercise the selection's own guard before the separate retirement hook.
    assert!(
        fixture
            .host
            .authority
            .revoke(anyremote_session::WindowsSessionReason::ExplicitReturn)
            .unwrap()
    );
    assert!(fixture.host.authority.info().revision > original_revision);
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let rejected = fixture.drain();
    assert_eq!(errors(&rejected, 611), [ErrorCode::SessionUnavailable]);
    assert!(selections(&rejected).is_empty());
    assert!(fixture.host.view_selection_deadline().is_none());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );

    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let later = fixture.drain();
    assert!(errors(&later, 611).is_empty() && selections(&later).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_unactivated();
}

#[test]
fn new_ready_desktop_revision_cannot_resume_the_old_selection() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::new_ready_desktop_revision_cannot_resume_the_old_selection"
    )) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(612, 2).unwrap();
    fixture.drain();
    let original_revision = fixture.host.input_desktop.current().revision;
    // Simulate an away-and-back hint whose latest native name is Default.
    // Mark the new revision ready to test the exact epoch check, rather than
    // merely the temporary not-ready gate. No OS desktop API is invoked here.
    fixture
        .host
        .input_desktop
        .test_set_state(anyremote_session::InputDesktopState::DefaultActive);
    let changed = fixture.host.input_desktop.poll(true).unwrap().unwrap();
    assert!(changed.revision > original_revision);
    fixture.host.desktop_ready_revision = Some(changed.revision);
    assert!(fixture.host.ordinary_desktop_ready());
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let rejected = fixture.drain();
    assert_eq!(errors(&rejected, 612), [ErrorCode::SessionUnavailable]);
    assert!(selections(&rejected).is_empty());
    assert!(fixture.host.view_selection_deadline().is_none());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );

    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let later = fixture.drain();
    assert!(errors(&later, 612).is_empty() && selections(&later).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_unactivated();
}

#[test]
fn old_view_mode_and_activation_are_rejected_without_superseding_selection() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::old_view_mode_and_activation_are_rejected_without_superseding_selection"
    )) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(613, 2).unwrap();
    fixture.drain();
    let deadline = fixture.host.view_selection_deadline().unwrap();
    let before = fixture.targets[0].snapshot().unwrap();
    for (id, command) in [
        (614, Command::Activate { attachment: 1 }),
        (
            615,
            Command::SetWindowMode {
                attachment: 1,
                generation: 1,
                action: anyremote_session::WindowModeAction::Minimize,
            },
        ),
    ] {
        fixture.host.message(Message::Control {
            connection: fixture.connection,
            request: ControlRequest {
                id: RequestId::new(id).unwrap(),
                command,
            },
        });
    }
    let rejected = fixture.drain();
    assert_eq!(errors(&rejected, 614), [ErrorCode::Busy]);
    assert_eq!(errors(&rejected, 615), [ErrorCode::Busy]);
    assert!(errors(&rejected, 613).is_empty() && selections(&rejected).is_empty());
    assert!(!rejected.iter().any(|event| matches!(
        event,
        ServerEvent::Activation { .. } | ServerEvent::WindowModeResult { .. }
    )));
    assert_eq!(fixture.host.view_selection_deadline(), Some(deadline));
    assert!(!fixture.host.viewport.busy());
    assert!(!fixture.host.viewport.manages_placement());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    let after = fixture.targets[0].snapshot().unwrap();
    assert_eq!(
        (after.window, after.client, after.minimized, after.maximized),
        (
            before.window,
            before.client,
            before.minimized,
            before.maximized
        )
    );
    fixture.assert_unactivated();

    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let completed = fixture.drain();
    assert_eq!(selections(&completed), [(613, 2)]);
    assert!(errors(&completed, 613).is_empty());
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    fixture.assert_unactivated();
}
