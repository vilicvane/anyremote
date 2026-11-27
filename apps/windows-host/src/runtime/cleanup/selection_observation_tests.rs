//! Real owned hidden roots and native WinEvent ordering. Discovery injection
//! changes only when the event arrives; the production final check returns the
//! error. No selection, input, native validation or deadline is substituted.
use super::*;

fn pending_after_native_hint(request: u64) -> (Fixture, Window, TrackedWindow, Instant) {
    let mut fixture = Fixture::new();
    let marker_window = Window::new();
    let marker = fixture.host.tracker.track(marker_window.0).unwrap();
    // Consume creation notifications before taking the real discovery sample.
    native_test_desktop::location_marker(&fixture.host.tracker, &marker);
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(request, 2).unwrap();
    let deadline = fixture.host.view_selection_deadline().unwrap();
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, CleanupResult::Complete);
    fixture.host.advance_view_selection_with(|host| {
        host.observe_with(|tracker| {
            let desktop = tracker.discover()?;
            native_test_desktop::location_marker(tracker, &marker);
            Ok(desktop)
        });
        assert!(host.catalog_fault.is_none());
        assert!(host.observation_recovery.is_none());
        assert!(host.observed < host.tracker.revision());
        // This is the same final check require_observed uses, not a fabricated
        // ErrorCode or callback that always returns the expected error.
        let result = host.check_observed();
        assert!(matches!(
            result.as_ref().unwrap_err().downcast_ref(),
            Some(anyremote_windows_control::Error::StateChanged)
        ));
        result
    });
    assert_eq!(fixture.host.view_selection_deadline(), Some(deadline));
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    let waiting = fixture.drain();
    assert!(selections(&waiting).is_empty() && errors(&waiting, request).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_catalog_admitted();
    (fixture, marker_window, marker, deadline)
}

#[test]
fn real_native_hint_defers_one_selection_until_a_new_committed_observation() {
    if isolated(
        "observation::real_native_hint_defers_one_selection_until_a_new_committed_observation",
    ) {
        return;
    }
    let (mut fixture, _marker_window, marker, deadline) = pending_after_native_hint(620);
    let committed = fixture.host.observed;
    // Neither ordinary wakes nor another raw tracker revision retries admission.
    for _ in 0..2 {
        fixture
            .host
            .advance_view_selection_with(|_| panic!("same observation retried"));
    }
    native_test_desktop::location_marker(&fixture.host.tracker, &fixture.targets[1]);
    native_test_desktop::location_marker(&fixture.host.tracker, &marker);
    fixture
        .host
        .advance_view_selection_with(|_| panic!("raw hint retried admission"));
    assert_eq!(fixture.host.observed, committed);
    assert_eq!(fixture.host.view_selection_deadline(), Some(deadline));
    fixture.advance_until_terminal();
    let selected = fixture.drain();
    assert_eq!(selections(&selected), [(620, 2)]);
    assert!(errors(&selected, 620).is_empty());
    assert!(fixture.host.observed > committed);
    fixture.assert_catalog_admitted();
    fixture.assert_unactivated();
    for _ in 0..2 {
        fixture
            .host
            .advance_view_selection_with(|_| panic!("completed request replayed"));
    }
    let later = fixture.drain();
    assert!(selections(&later).is_empty() && errors(&later, 620).is_empty());
}

#[test]
fn incomplete_first_observation_keeps_the_original_selection_until_catalog_commit() {
    if isolated(
        "observation::incomplete_first_observation_keeps_the_original_selection_until_catalog_commit",
    ) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(623, 2).unwrap();
    let deadline = fixture.host.view_selection_deadline().unwrap();
    let generation = fixture.host.observation_generation;
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, CleanupResult::Complete);
    fixture.host.advance_view_selection_with(|host| {
        host.observe_with(|_| Err(anyremote_windows_control::Error::StateChanged.into()));
        assert!(host.observation_recovery.is_some());
        host.check_observed()
    });
    assert_eq!(fixture.host.view_selection_deadline(), Some(deadline));
    assert_eq!(fixture.host.observation_generation, generation);
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    fixture
        .host
        .advance_view_selection_with(|_| panic!("retried without a catalog commit"));
    let waiting = fixture.drain();
    assert!(selections(&waiting).is_empty() && errors(&waiting, 623).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);

    fixture.advance_until_terminal();
    let events = fixture.drain();
    assert!(errors(&events, 623).is_empty(), "{events:?}");
    assert_eq!(selections(&events), [(623, 2)]);
    assert_ne!(fixture.host.observation_generation, generation);
    fixture.assert_catalog_admitted();
    fixture.assert_unactivated();
}

#[derive(Clone, Copy, Debug)]
enum End {
    Revoke,
    Retire,
    Expire,
    Fault,
    Close,
    Supersede,
    Disconnect,
}

#[test]
fn deferred_observation_preserves_terminal_authority_and_lifetime_failures() {
    if isolated(
        "observation::deferred_observation_preserves_terminal_authority_and_lifetime_failures",
    ) {
        return;
    }
    for end in [
        End::Revoke,
        End::Retire,
        End::Expire,
        End::Fault,
        End::Close,
        End::Supersede,
        End::Disconnect,
    ] {
        let (mut fixture, _marker_window, _marker, _) = pending_after_native_hint(621);
        let expected = match end {
            End::Revoke => {
                assert!(
                    fixture
                        .host
                        .authority
                        .revoke(anyremote_session::WindowsSessionReason::ExplicitReturn)
                        .unwrap()
                );
                Some(ErrorCode::SessionUnavailable)
            }
            End::Retire => {
                fixture
                    .host
                    .retire_view_unsolicited(2, RetirementReason::SourceClosed);
                Some(ErrorCode::StaleAttachment)
            }
            End::Expire => {
                fixture.host.expire_view_selection_for_test();
                Some(ErrorCode::CleanupPending)
            }
            End::Fault => {
                fixture
                    .host
                    .observe_with(|_| anyhow::bail!("controlled fatal discovery error"));
                assert!(fixture.host.catalog_fault.is_some());
                Some(ErrorCode::StaleAttachment)
            }
            End::Close => {
                // SAFETY: this fixture's own never-shown target on its UI thread.
                unsafe { DestroyWindow(fixture._windows[1].0).unwrap() };
                assert!(fixture.targets[1].validate().is_err());
                Some(ErrorCode::SourceClosed)
            }
            End::Supersede => {
                fixture.select(622, 1).unwrap();
                Some(ErrorCode::Busy)
            }
            End::Disconnect => {
                fixture.host.disconnect(fixture.connection);
                None
            }
        };
        fixture
            .host
            .advance_view_selection_with(|_| panic!("terminal scope retried: {end:?}"));
        assert!(fixture.host.view_selection_deadline().is_none(), "{end:?}");
        let events = fixture.drain();
        if let Some(expected) = expected {
            assert_eq!(errors(&events, 621), [expected], "{end:?}: {events:?}");
        }
        assert!(
            !selections(&events).iter().any(|(_, view)| *view == 2),
            "{end:?}"
        );
        for _ in 0..2 {
            fixture
                .host
                .advance_view_selection_with(|_| panic!("terminal request replayed: {end:?}"));
        }
        let later = fixture.drain();
        assert!(
            selections(&later).is_empty() && errors(&later, 621).is_empty(),
            "{end:?}"
        );
    }
}
