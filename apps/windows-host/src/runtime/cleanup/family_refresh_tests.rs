//! Cached family refresh after a delivered native event. No input is injected;
//! the real controller has no pressed keys/buttons and all HWNDs remain hidden.
use super::*;

#[test]
fn pending_scope_cleanup_keeps_current_and_parked_video_and_blocks_input() {
    if isolated(
        "family_refresh::pending_scope_cleanup_keeps_current_and_parked_video_and_blocks_input",
    ) {
        return;
    }
    use anyremote_windows_control::{CleanupError, ControlError, ControlFailure, Error};

    let mut fixture = Fixture::new();
    fixture.held(CleanupResult::Complete);
    fixture
        .host
        .refresh_family_with(|_, targets| {
            assert_eq!(targets.len(), 1);
            Err(ControlError {
                cause: ControlFailure::Native(Error::CleanupPending),
                cleanup: Some(Box::new(CleanupError {
                    keyboard: None,
                    pointer: Some(Error::OutsideTarget),
                })),
            })
        })
        .unwrap();
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    assert!(
        fixture
            .host
            .state
            .claim_control(fixture.connection, 1)
            .is_err()
    );
    // A new observation can publish current surfaces while the old controller
    // retains its native cleanup state. Only the scheduler may retry cleanup.
    fixture
        .host
        .refresh_family_with(|_, _| panic!("retried native cleanup during observation"))
        .unwrap();
    fixture.host.refresh_parallel_families().unwrap();
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert!(fixture.host.parallel.parked.contains_key(&2));
    assert_eq!(fixture.host.state.snapshot().attachments.len(), 2);
    assert!(fixture.drain().iter().all(|event| !matches!(
        event,
        ServerEvent::AttachmentRetired { .. } | ServerEvent::Fault { .. }
    )));
    // The real hidden fixture has no physical button held.
    assert_eq!(fixture.host.poll_cleanup(true), CleanupResult::Complete);
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    fixture.host.refresh_family().unwrap();
    let evidence = fixture
        .host
        .refresh_family_with(|_, _| {
            Err(ControlError {
                cause: ControlFailure::Native(Error::StaleTarget),
                cleanup: None,
            })
        })
        .unwrap_err();
    assert!(matches!(
        evidence.downcast_ref::<ControlError>().unwrap().cause,
        ControlFailure::Native(Error::StaleTarget)
    ));
}

fn owned_popup(fixture: &mut Fixture, index: usize) -> Window {
    let root = &fixture.targets[index];
    // SAFETY: this thread owns the hidden popup and its hidden owner. Neither
    // WS_VISIBLE nor activation/input APIs are used.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("family refresh fixture"),
            WS_POPUP,
            0,
            0,
            90,
            50,
            Some(root.hwnd()),
            None,
            None,
            None,
        )
        .unwrap()
    });
    let target = fixture.host.tracker.track(window.0).unwrap();
    let snapshot = native_test_desktop::snapshot_before(
        &fixture.host.tracker,
        &target,
        Instant::now() + Duration::from_secs(2),
    );
    assert_eq!(snapshot.owner, Some(root.hwnd()));
    assert!(!snapshot.visible);
    let app_id = fixture.host.catalog.members[&root.id().value()].app_id;
    // Represent an already-known hidden popup, without adding an application
    // grant. Real reconciliation below must regenerate its owner/role/z-order.
    fixture.host.catalog.members.insert(
        target.id().value(),
        crate::family::Member {
            target,
            snapshot,
            app_id,
            app_name: None,
            app_group_id: None,
            parent: Some(root.id().value()),
            role: WindowRole::Owned,
            no_activate: false,
            click_through: false,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            z_order: u32::MAX,
        },
    );
    window
}

#[test]
fn refresh_keeps_each_committed_root_after_native_events_and_still_retires_authority() {
    if isolated(
        "family_refresh::refresh_keeps_each_committed_root_after_native_events_and_still_retires_authority",
    ) {
        return;
    }
    let mut fixture = Fixture::new();
    let popups = [owned_popup(&mut fixture, 0), owned_popup(&mut fixture, 1)];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        fixture.host.observe();
        if fixture.host.announced.len() == 4 && fixture.host.observation_recovery.is_none() {
            break;
        }
        assert!(fixture.host.catalog_fault.is_none());
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "fixture family was not committed");
        let wake = fixture.host.tracker.revision();
        fixture
            .host
            .tracker
            .wait_for_change(wake, Some(remaining.min(Duration::from_millis(10))))
            .unwrap();
    }
    let committed = fixture.targets.each_ref().map(|target| {
        let family = fixture.host.catalog.family(target.id().value()).unwrap();
        assert_eq!(family.len(), 2);
        assert_ne!(family[0].target.id(), target.id());
        assert_eq!(family[0].role, WindowRole::Owned);
        assert_eq!(family[0].snapshot.owner, Some(target.hwnd()));
        fixture.host.catalog.members[&target.id().value()]
            .snapshot
            .clone()
    });
    fixture.held(CleanupResult::Complete);
    fixture.drain();
    let input = fixture
        .host
        .active
        .as_ref()
        .unwrap()
        .input_snapshot()
        .unwrap();
    for (target, previous) in fixture.targets.iter().zip(&committed) {
        native_test_desktop::location_marker(&fixture.host.tracker, target);
        assert!(fixture.host.tracker.revision() > previous.revision);
    }
    fixture.host.refresh_family().unwrap();
    fixture.host.refresh_parallel_families().unwrap();
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Held { attachment: 1 }
    );
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap(),
        input
    );
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .view
            .window()
            .unwrap()
            .previous,
        committed[0]
    );
    assert!(fixture.drain().is_empty());
    // Activation of the parked view carries its own cached root snapshot; a
    // higher-z owned popup must never substitute for either root.
    fixture.select(850, 2).unwrap();
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .view
            .window()
            .unwrap()
            .previous,
        committed[1]
    );
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(2, CleanupResult::Complete);
    fixture
        .host
        .state
        .claim_control(fixture.connection, 2)
        .unwrap();
    let revision = fixture.host.authority.info().revision;
    fixture
        .host
        .session_control(
            fixture.connection,
            &ControlRequest {
                id: RequestId::new(851).unwrap(),
                command: Command::ReturnLocal {
                    expected_revision: revision,
                },
            },
        )
        .unwrap();
    assert!(!fixture.host.authority.allowed());
    assert!(fixture.host.active.is_none() && fixture.host.parallel.parked.is_empty());
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    drop(popups);
    drop(fixture);
}
