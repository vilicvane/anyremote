//! Real Runtime, strong hidden HWNDs, catalog and input controllers; no input
//! is injected. The bound gesture/foreground root/authority/epoch proof is
//! substituted; retaining a held press does not require an entered native loop.
use super::*;
use anyremote_windows_control::Error as ControlError;
use std::cell::Cell;

fn seal(fixture: &mut Fixture) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let previous = fixture.host.observation_generation;
    loop {
        let wake = fixture.host.tracker.revision();
        fixture
            .host
            .observe_with_gesture(|tracker| Ok(tracker.discover()?), |_, _| true);
        // A completed native catalog is the recovery milestone. An unrelated
        // desktop event can immediately make it too old for a new input write.
        if fixture.host.observation_generation != previous {
            fixture.assert_catalog_admitted();
            return;
        }
        assert!(fixture.host.catalog_fault.is_none());
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "fixture observation did not complete");
        fixture
            .host
            .tracker
            .wait_for_change(wake, Some(remaining.min(Duration::from_millis(10))))
            .unwrap();
    }
}

fn prepared() -> Fixture {
    let mut fixture = Fixture::new();
    seal(&mut fixture);
    fixture.held(CleanupResult::Complete);
    fixture.drain();
    // A real delivered native hint makes observe enter discovery. No revision
    // is manually sealed, and no fake directory is published.
    native_test_desktop::location_marker(&fixture.host.tracker, &fixture.targets[0]);
    fixture
}

#[test]
fn key_preflight_refreshes_a_superseded_catalog_before_consuming_input() {
    if isolated("recovery::key_preflight_refreshes_a_superseded_catalog_before_consuming_input") {
        return;
    }
    let mut fixture = prepared();
    let host = &mut fixture.host;
    let revision = host.tracker.revision();
    let input = host.active.as_ref().unwrap().input_snapshot();
    let generation = host.observation_generation;
    assert!(host.window_revision_advanced());
    let result = host.finish_key_observation(fixture.connection, 1);
    assert!(host.observed >= revision);
    assert_eq!(host.observation_generation, generation + 1);
    if let Err(error) = result {
        // Another real event may have reached the tracker during this read.
        assert!(host.window_revision_advanced(), "{error:#}");
    }
    assert_eq!(host.active.as_ref().unwrap().input_snapshot(), input);
    assert_eq!(
        host.state.snapshot().lease,
        LeaseState::Held { attachment: 1 }
    );

    // An incomplete catalog must finish its existing recovery. A keyboard
    // request cannot take a second sample to revive a released controller.
    native_test_desktop::location_marker(&host.tracker, &fixture.targets[0]);
    host.observe_with(|_| Err(ControlError::StateChanged.into()));
    assert!(host.observation_recovery.as_ref().unwrap().cleanup_started);
    let generation = host.observation_generation;
    assert!(host.finish_key_observation(fixture.connection, 2).is_err());
    assert_eq!(host.observation_generation, generation);
}

fn fail(fixture: &mut Fixture, error: ControlError, proof: bool) {
    fixture.host.observe_with_gesture(
        |_| Err(error.into()),
        |host, _| {
            let active = host.active.as_ref().unwrap();
            let target = &active.view.window().unwrap().target;
            target.validate().unwrap();
            assert_eq!(
                host.announced[&target.id().value()].window_id,
                target.id().value()
            );
            assert_eq!(
                host.state.snapshot().lease,
                LeaseState::Held { attachment: 1 }
            );
            proof
        },
    );
}

#[test]
fn unpublished_native_race_preserves_bound_resources_but_not_new_write_admission() {
    if isolated(
        "recovery::unpublished_native_race_preserves_bound_resources_but_not_new_write_admission",
    ) {
        return;
    }
    let mut fixture = prepared();
    let input = fixture.host.active.as_ref().unwrap().input_snapshot();
    let directory = fixture.host.announced.clone();
    let committed = fixture.host.observed;
    fail(&mut fixture, ControlError::StateChanged, true);
    let started = fixture.host.observation_recovery.as_ref().unwrap().started;
    for _ in 0..2 {
        assert_eq!(
            fixture.host.state.snapshot().lease,
            LeaseState::Held { attachment: 1 }
        );
        assert_eq!(
            fixture.host.active.as_ref().unwrap().input_snapshot(),
            input
        );
        assert_eq!(fixture.host.announced, directory);
        assert_eq!(fixture.host.observed, committed);
        assert!(
            !fixture
                .host
                .observation_recovery
                .as_ref()
                .unwrap()
                .cleanup_started
        );
        // This is require_observed's production final gate, before any native
        // writer. Retaining the gesture must not make new input admissible.
        let error = fixture.host.check_observed().unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(ControlError::StateChanged)
        ));
        assert!(fixture.drain().is_empty());
        fail(&mut fixture, ControlError::StateChanged, true);
        assert_eq!(
            fixture.host.observation_recovery.as_ref().unwrap().started,
            started
        );
    }
    seal(&mut fixture);
    assert!(fixture.host.observation_recovery.is_none());
    assert!(fixture.host.observed > committed);
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Held { attachment: 1 }
    );
    assert_eq!(
        fixture.host.active.as_ref().unwrap().input_snapshot(),
        input
    );
    fixture.assert_catalog_admitted();
    fixture.assert_unactivated();
}

#[test]
fn a_later_invalid_proof_or_native_identity_error_cleans_once_and_never_revives() {
    if isolated(
        "recovery::a_later_invalid_proof_or_native_identity_error_cleans_once_and_never_revives",
    ) {
        return;
    }
    for make_error in [
        || ControlError::StateChanged,
        || ControlError::Closed,
        || ControlError::StaleTarget,
    ] {
        let mut fixture = prepared();
        fail(&mut fixture, make_error(), true);
        let calls = Cell::new(0);
        fixture.host.observe_with_gesture(
            |_| Err(make_error().into()),
            |_, _| {
                calls.set(calls.get() + 1);
                false
            },
        );
        // Transient discovery races (StateChanged, Closed, StaleTarget from an
        // unrelated closing popup/sibling) consult the live root gesture proof;
        // once that proof returns false, cleanup starts once and never revives.
        assert_eq!(calls.get(), 1);
        assert!(
            fixture
                .host
                .observation_recovery
                .as_ref()
                .unwrap()
                .cleanup_started
        );
        assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
        let terminal = fixture.drain();
        assert!(terminal.iter().any(|event| matches!(
            event,
            ServerEvent::Lease {
                lease: LeaseState::Available
            }
        )));
        fixture.host.observe_with_gesture(
            |_| Err(ControlError::StateChanged.into()),
            |_, _| panic!("an already-cleaned gesture was reconsidered"),
        );
        assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
        assert!(fixture.drain().is_empty());
    }
}

#[test]
fn recovery_keeps_its_deadline_and_return_disconnect_and_fault_still_retire() {
    if isolated(
        "recovery::recovery_keeps_its_deadline_and_return_disconnect_and_fault_still_retire",
    ) {
        return;
    }
    for end in ["expiry", "return", "disconnect", "fault"] {
        let mut fixture = prepared();
        fail(&mut fixture, ControlError::StateChanged, true);
        match end {
            "expiry" => {
                fixture.host.observation_recovery.as_mut().unwrap().started =
                    Instant::now() - Duration::from_secs(1);
                fixture.host.observe_with_gesture(
                    |_| Err(ControlError::StateChanged.into()),
                    |_, _| panic!("expired recovery consulted a gesture proof"),
                );
                assert!(fixture.host.catalog_fault.is_some());
            }
            "return" => {
                let revision = fixture.host.authority.info().revision;
                fixture
                    .host
                    .session_control(
                        fixture.connection,
                        &ControlRequest {
                            id: RequestId::new(860).unwrap(),
                            command: Command::ReturnLocal {
                                expected_revision: revision,
                            },
                        },
                    )
                    .unwrap();
                assert!(!fixture.host.authority.allowed());
            }
            "disconnect" => fixture.host.disconnect(fixture.connection),
            "fault" => {
                fixture.host.observe_with_gesture(
                    |_| anyhow::bail!("terminal discovery failure"),
                    |_, _| panic!("fatal error consulted a gesture proof"),
                );
                assert!(fixture.host.catalog_fault.is_some());
            }
            _ => unreachable!(),
        }
        assert!(fixture.host.active.is_none(), "{end}");
        assert!(fixture.host.parallel.parked.is_empty(), "{end}");
        assert_eq!(
            fixture.host.state.snapshot().lease,
            LeaseState::Available,
            "{end}"
        );
        for target in &fixture.targets {
            target.validate().unwrap();
        }
    }
}

#[test]
fn current_grants_override_a_still_published_managed_or_desktop_member() {
    if isolated("recovery::current_grants_override_a_still_published_managed_or_desktop_member") {
        return;
    }
    native_test_desktop::run(|| {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: opt out only this fresh, non-input fixture thread before its
        // first HWND. No implicit IME thread may outlive the owned desktop.
        assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });
        // SAFETY: visible only on the owned non-input desktop, with activation
        // disabled. This thread owns and destroys the HWND; no input is sent.
        let window = Window(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("observation grant fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                40,
                40,
                320,
                180,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();
        native_test_desktop::location_marker(&tracker, &target);
        let discover = || {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match tracker.discover() {
                    Ok(desktop) => break desktop,
                    Err(ControlError::StateChanged) if Instant::now() < deadline => {
                        std::thread::yield_now()
                    }
                    Err(error) => panic!("private grant observation failed: {error}"),
                }
            }
        };
        let processes = || vec![native::ProcessLease::open(std::process::id()).unwrap()];
        let mut managed = Catalog::default();
        let old = managed.reserve_managed().unwrap();
        managed.update_managed(old, processes()).unwrap();
        let observation = managed
            .observe(discover(), None, &Default::default())
            .unwrap();
        managed.apply(observation);
        let id = target.id().value();
        let original = managed.members[&id].snapshot.clone();
        assert_eq!(managed.members[&id].app_id, old);
        assert!(managed.retains_root_grant(old, &original, false));
        assert!(managed.update_managed(old, Vec::new()).unwrap());
        assert!(!managed.retains_root_grant(old, &original, false));
        assert_eq!(
            managed.members[&id].app_id, old,
            "old directory is still published"
        );
        let replacement = managed.reserve_managed().unwrap();
        managed.update_managed(replacement, processes()).unwrap();
        assert!(managed.retains_root_grant(replacement, &original, false));
        assert!(!managed.retains_root_grant(old, &original, false));
        managed.retire_managed(replacement);
        assert!(!managed.retains_root_grant(replacement, &original, false));
        assert_eq!(managed.members[&id].target.id(), target.id());

        let mut seed = Catalog::default();
        seed.authorize(target.clone(), false).unwrap();
        let app = seed.members[&id].app_id;
        assert!(seed.retains_root_grant(app, &original, false));
        assert!(!seed.retains_root_grant(app + 1, &original, true));

        let mut desktop = Catalog::default();
        let grant = crate::native::desktop_windows::DesktopEligible {
            roots: std::collections::HashSet::from([id]),
            owned: Default::default(),
            overlays: Default::default(),
        };
        let observation = desktop
            .observe(discover(), Some(&grant), &Default::default())
            .unwrap();
        desktop.apply(observation);
        let app = desktop.members[&id].app_id;
        assert!(desktop.retains_root_grant(app, &original, true));
        assert!(!desktop.retains_root_grant(app, &original, false));
        assert!(!desktop.retains_root_grant(app + 1, &original, true));
        target.validate().unwrap();
    });
}
