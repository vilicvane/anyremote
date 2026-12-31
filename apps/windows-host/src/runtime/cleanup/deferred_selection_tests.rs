//! Real selected/parked HWND resources and Runtime paths. Only the external TSF
//! adapter's cleanup observation is substituted; no TSF, capture or input is sent.
use super::*;

#[path = "family_refresh_tests.rs"]
mod family_refresh;
#[path = "selection_lifetime_tests.rs"]
mod lifetime;
#[path = "selection_observation_tests.rs"]
mod observation;
#[path = "observation_recovery_tests.rs"]
mod recovery;

fn isolated(name: &str) -> bool {
    // The real input controller requires the active Default desktop. Retain the
    // existing parent-side guard across each child's complete HWND lifetime;
    // successful selection still observes that desktop through production code.
    static SELECTION_DESKTOP: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _desktop = SELECTION_DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    native_test_desktop::isolated(&format!("{}::{name}", module_path!()))
}

struct Fixture {
    host: Runtime,
    events: mpsc::Receiver<Outbound>,
    connection: u64,
    targets: [TrackedWindow; 2],
    // Runtime/controllers/trackers drop before their own hidden native windows.
    _windows: [Window; 2],
    _apartment: native::Apartment,
}

impl Fixture {
    fn new() -> Self {
        // Build actual granted roots and attachments, without requiring the
        // unrelated Default desktop to become quiescent before the request.
        // Successful deferred selection performs its own real catalog admission
        // after text cleanup; cancellation and failure paths do not need it.
        let apartment = native::Apartment::new().unwrap();
        let windows = [Window::new(), Window::new()];
        let (mut host, peer, events, _) = broker_runtime(false, false);
        host.input_broker.take();
        drop(peer);
        host.state = SessionState::new(1).unwrap();
        let connection = host
            .state
            .connect("deferred selection fixture".into())
            .unwrap();
        host.media_routes
            .add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
        let targets = windows
            .each_ref()
            .map(|window| host.tracker.track(window.0).unwrap());
        for target in &targets {
            host.catalog.authorize(target.clone(), false).unwrap();
        }
        for (index, target) in targets.iter().enumerate() {
            host.attach_window(
                connection,
                RequestId::new(400 + index as u64).unwrap(),
                target.id().value(),
            )
            .unwrap();
        }
        host.active
            .as_mut()
            .unwrap()
            .view
            .window_mut()
            .unwrap()
            .input_epoch_floor = 7;
        let mut fixture = Self {
            host,
            events,
            connection,
            targets,
            _windows: windows,
            _apartment: apartment,
        };
        assert!(fixture.host.ordinary_desktop_ready());
        assert_eq!(fixture.host.observed, 0);
        assert!(fixture.host.announced.is_empty());
        assert_eq!(fixture.host.catalog.members.len(), 2);
        for target in &fixture.targets {
            target.validate().unwrap();
            let member = &fixture.host.catalog.members[&target.id().value()];
            assert_eq!(member.target.id(), target.id());
            assert_eq!(member.role, WindowRole::Independent);
        }
        assert_eq!(fixture.host.state.snapshot().attachments.len(), 2);
        assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
        assert!(fixture.host.parallel.parked.contains_key(&2));
        fixture.drain();
        fixture
    }

    fn held(&mut self, cleanup: CleanupResult) {
        self.host.text.set_cleanup_observation_for_test(1, cleanup);
        self.host.state.claim_control(self.connection, 1).unwrap();
    }

    fn releasing(&mut self, cleanup: CleanupResult) {
        self.held(cleanup);
        self.host.state.begin_release(1).unwrap();
    }

    fn select(&mut self, request: u64, attachment: u64) -> Result<()> {
        self.host.select_view(
            self.connection,
            RequestId::new(request).unwrap(),
            attachment,
        )
    }

    fn drain(&mut self) -> Vec<ServerEvent> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .map(|event| match event {
                Outbound::Control(event) | Outbound::Input(event) => event,
            })
            .collect()
    }

    fn complete(&mut self) {
        self.host
            .text
            .set_cleanup_observation_for_test(1, CleanupResult::Complete);
        self.host.advance_view_selection();
    }

    fn advance_until_terminal(&mut self) {
        drive_pending_selection(&mut self.host);
    }

    fn assert_catalog_admitted(&self) {
        // Assert the successful selection's real observation, without imposing
        // a later global revision equality that a new WinEvent can invalidate.
        assert_ne!(self.host.observed, 0);
        assert!(self.host.catalog_fault.is_none());
        assert!(self.host.observation_recovery.is_none());
        assert_eq!(self.host.announced.len(), 2);
        for target in &self.targets {
            target.validate().unwrap();
            let member = &self.host.catalog.members[&target.id().value()];
            let announced = &self.host.announced[&target.id().value()];
            assert_eq!(member.target.id(), target.id());
            assert_eq!(announced.window_id, target.id().value());
            assert_eq!(announced.app_id, member.app_id);
            assert_eq!(announced.role, WindowRole::Independent);
        }
    }

    fn assert_unactivated(&self) {
        assert!(self.host.activation.is_none());
        for target in &self.targets {
            let current = target.snapshot().unwrap();
            assert!(!current.visible && !current.foreground);
        }
        let input = self.host.active.as_ref().unwrap().input_snapshot().unwrap();
        assert!(!input.keyboard.synchronized);
        assert!(input.keyboard.pressed.is_empty());
        assert!(input.buttons.is_empty());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // End only this test's substituted adapter observation. No native TSF
        // lease or physical input exists, and all actual resources close normally.
        self.host
            .text
            .set_cleanup_observation_for_test(1, CleanupResult::Complete);
        self.host.disconnect(self.connection);
    }
}

fn errors(events: &[ServerEvent], request: u64) -> Vec<ErrorCode> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Error {
                request_id, error, ..
            } if request_id.get() == request => Some(error.code),
            _ => None,
        })
        .collect()
}

#[test]
fn selection_waits_for_actual_text_complete_and_replies_once_without_input_or_activation() {
    if isolated(
        "selection_waits_for_actual_text_complete_and_replies_once_without_input_or_activation",
    ) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.held(crate::text::pending_cleanup());
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Held { attachment: 1 }
    );
    let a_worker = fixture.host.media_routes.worker(1).unwrap();
    let b_worker = fixture.host.media_routes.worker(2).unwrap();
    fixture.select(500, 2).unwrap();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let waiting = fixture.drain();
    assert!(selections(&waiting).is_empty());
    assert!(errors(&waiting, 500).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap()
            .keyboard
            .epoch,
        7
    );
    fixture.assert_unactivated();
    fixture.complete();
    fixture.advance_until_terminal();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let done = fixture.drain();
    assert_eq!(selections(&done), [(500, 2)]);
    assert!(errors(&done, 500).is_empty());
    fixture.assert_catalog_admitted();
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 2);
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap()
            .keyboard
            .epoch,
        0
    );
    assert!(fixture.host.parallel.parked.contains_key(&1));
    assert!(Rc::ptr_eq(
        &fixture.host.media_routes.worker(1).unwrap(),
        &a_worker
    ));
    assert!(Rc::ptr_eq(
        &fixture.host.media_routes.worker(2).unwrap(),
        &b_worker
    ));
    fixture.assert_unactivated();
    assert!(
        !done
            .iter()
            .any(|event| matches!(event, ServerEvent::Activation { .. }))
    );
}

#[test]
fn failed_text_cleanup_is_rejected_and_later_complete_does_not_select() {
    if isolated("failed_text_cleanup_is_rejected_and_later_complete_does_not_select") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(pending());
    let error = fixture.select(501, 2).unwrap_err();
    assert_eq!(control_error_code(&error), ErrorCode::CleanupPending);
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.complete();
    fixture.host.advance_view_selection();
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert!(selections(&fixture.drain()).is_empty());
    fixture.assert_unactivated();
}

#[test]
fn fresh_text_failure_overrides_cached_in_progress_and_finishes_request_once() {
    if isolated("fresh_text_failure_overrides_cached_in_progress_and_finishes_request_once") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(502, 2).unwrap();
    fixture.drain();
    let recovery = fixture
        .host
        .cleanup_recovery
        .as_mut()
        .expect("pending cleanup retained");
    assert!(
        matches!(&recovery.result, CleanupResult::Pending { error } if error.code == ErrorCode::TextCleanupInProgress)
    );
    // Keep the old retry cache unexpired. Both observations are non-Complete,
    // so the existing text_complete boolean alone cannot reveal this failure.
    recovery.next = Some(Instant::now() + Duration::from_secs(60));
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, pending());
    fixture.host.advance_view_selection();
    let failed = fixture.drain();
    assert_eq!(errors(&failed, 502), [ErrorCode::CleanupPending]);
    assert!(selections(&failed).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let later = fixture.drain();
    assert!(selections(&later).is_empty() && errors(&later, 502).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_unactivated();
}

#[test]
fn explicit_selection_of_current_view_cancels_the_waiting_switch() {
    if isolated("explicit_selection_of_current_view_cancels_the_waiting_switch") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(503, 2).unwrap();
    assert!(fixture.host.view_selection_deadline().is_some());
    let waiting = fixture.drain();
    assert!(selections(&waiting).is_empty() && errors(&waiting, 503).is_empty());
    fixture.select(504, 1).unwrap();
    let selected = fixture.drain();
    assert_eq!(selections(&selected), [(504, 1)]);
    assert_eq!(errors(&selected, 503), [ErrorCode::Busy]);
    assert!(fixture.host.view_selection_deadline().is_none());
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    assert_eq!(fixture.host.observed, 0);
    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let later = fixture.drain();
    assert!(selections(&later).is_empty() && errors(&later, 503).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_unactivated();
}

#[test]
fn retiring_the_waiting_target_never_selects_it_after_text_cleanup() {
    if isolated("retiring_the_waiting_target_never_selects_it_after_text_cleanup") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(505, 2).unwrap();
    fixture
        .host
        .retire_view_unsolicited(2, RetirementReason::SourceClosed);
    fixture.host.advance_view_selection();
    let retired = fixture.drain();
    assert!(selections(&retired).is_empty());
    assert_eq!(errors(&retired, 505), [ErrorCode::StaleAttachment]);
    assert!(fixture.host.view(2).is_none());
    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let later = fixture.drain();
    assert!(selections(&later).is_empty() && errors(&later, 505).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.assert_unactivated();
}

#[test]
fn expired_selection_fails_once_without_later_switch_or_restoring_input_lease() {
    if isolated("expired_selection_fails_once_without_later_switch_or_restoring_input_lease") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.releasing(crate::text::pending_cleanup());
    fixture.select(506, 2).unwrap();
    assert!(fixture.host.view_selection_deadline().is_some());
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    let before = fixture
        .host
        .active
        .as_ref()
        .unwrap()
        .input_snapshot()
        .unwrap();
    assert!(errors(&fixture.drain(), 506).is_empty());
    fixture.host.expire_view_selection_for_test();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let expired = fixture.drain();
    assert_eq!(errors(&expired, 506), [ErrorCode::CleanupPending]);
    assert!(selections(&expired).is_empty());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap(),
        before
    );
    assert_eq!(
        fixture.host.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    fixture.complete();
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    // Normal cleanup may finish after the request expires. It cannot reinstate
    // A's old input lease or resurrect B's already completed selection intent.
    assert_eq!(fixture.host.poll_cleanup(true), CleanupResult::Complete);
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    let later = fixture.drain();
    assert!(selections(&later).is_empty() && errors(&later, 506).is_empty());
    fixture.assert_unactivated();
}

#[test]
fn attach_defers_across_text_cleanup_in_progress_and_fails_closed_on_quarantine() {
    if isolated("attach_defers_across_text_cleanup_in_progress_and_fails_closed_on_quarantine") {
        return;
    }
    let extra_window = Window::new();
    let mut fixture = Fixture::new();
    let extra = fixture.host.tracker.track(extra_window.0).unwrap();
    fixture
        .host
        .catalog
        .authorize(extra.clone(), false)
        .unwrap();
    fixture
        .host
        .media_routes
        .add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
    let target_id = extra.id().value();

    // Native input quarantine (`CleanupPending`) must still fail closed immediately.
    fixture.releasing(CleanupResult::Pending {
        error: Runtime::failure(
            ErrorCode::CleanupPending,
            "native quarantine must fail closed",
        ),
    });
    fixture.host.message(Message::Control {
        connection: fixture.connection,
        request: ControlRequest {
            id: RequestId::new(601).unwrap(),
            command: Command::Attach {
                window_id: target_id,
            },
        },
    });
    let quarantine_events = fixture.drain();
    assert_eq!(errors(&quarantine_events, 601), [ErrorCode::CleanupPending]);
    assert!(fixture.host.pending_attaches.is_empty());

    // An active asynchronous TSF text-session close defers `Attach` instead of hard-failing.
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, crate::text::pending_cleanup());
    fixture.host.message(Message::Control {
        connection: fixture.connection,
        request: ControlRequest {
            id: RequestId::new(602).unwrap(),
            command: Command::Attach {
                window_id: target_id,
            },
        },
    });
    let deferred = fixture.drain();
    assert!(errors(&deferred, 602).is_empty(), "{deferred:?}");
    assert_eq!(fixture.host.pending_attaches.len(), 1);

    // Remains queued across ticks while text cleanup has not completed.
    fixture.host.advance_window_attaches();
    let still_waiting = fixture.drain();
    assert!(errors(&still_waiting, 602).is_empty(), "{still_waiting:?}");
    assert_eq!(fixture.host.pending_attaches.len(), 1);

    // Completes promptly once text cleanup finishes and catalog observes.
    fixture.complete();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.host.pending_attaches.is_empty() {
        assert!(
            Instant::now() < deadline,
            "deferred attach did not complete after text cleanup finished"
        );
        let wake = fixture.host.tracker.revision();
        fixture.host.observe();
        fixture.host.advance_window_attaches();
        if fixture.host.pending_attaches.is_empty() {
            break;
        }
        let next = fixture
            .host
            .observation_recovery
            .as_ref()
            .map_or(deadline, |recovery| recovery.next.min(deadline));
        fixture
            .host
            .tracker
            .wait_for_change(wake, Some(next.saturating_duration_since(Instant::now())))
            .unwrap();
    }
    let done = fixture.drain();
    assert!(errors(&done, 602).is_empty(), "{done:?}");
    assert!(
        done.iter().any(|event| matches!(
            event,
            ServerEvent::Attached {
                request_id,
                selected: false,
                ..
            } if request_id.get() == 602
        )),
        "{done:?}"
    );
    assert_eq!(fixture.host.state.snapshot().lease, LeaseState::Available);
}
