//! Real selected/parked HWND resources and Runtime paths. Only the external TSF
//! adapter's cleanup observation is substituted; no TSF, capture or input is sent.
use super::*;

#[path = "selection_lifetime_tests.rs"]
mod lifetime;

fn isolated(name: &str) -> bool {
    // These fixtures need a coherent catalog of the active Default desktop for
    // the real input controller. Another selection fixture creating/destroying
    // windows on that desktop can invalidate it even across child processes.
    // Hold the parent-side guard until its child exits with both windows closed.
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
        Self::with_catalog_observation(true)
    }

    fn with_catalog_observation(observe_catalog: bool) -> Self {
        // Full selection admission needs a coherent Default desktop catalog.
        // Bound its two setup observations together, before any request starts.
        // The expiry-only case retains the same native resources without this
        // unrelated readiness prerequisite or any fabricated observation seal.
        let setup_deadline = Instant::now() + Duration::from_secs(15);
        let apartment = native::Apartment::new().unwrap();
        let windows = [Window::new(), Window::new()];
        let (mut host, peer, mut events, _) = broker_runtime(false, false);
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
        if observe_catalog {
            settle(&mut host, &mut events, setup_deadline);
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
        if observe_catalog {
            settle(&mut fixture.host, &mut fixture.events, setup_deadline);
        }
        assert!(fixture.host.ordinary_desktop_ready());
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

fn settle(host: &mut Runtime, events: &mut mpsc::Receiver<Outbound>, deadline: Instant) {
    loop {
        // SAFETY: dispatch only messages for this exact test thread. Its two
        // own windows stay hidden; there is no input injection or activation.
        unsafe {
            let mut message = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                DispatchMessageW(&message);
            }
        }
        host.observe();
        while events.try_recv().is_ok() {}
        if host.catalog_fault.is_none()
            && host.observation_recovery.is_none()
            && host.observed == host.tracker.revision()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "catalog did not settle: fault={:?}, recovery={}, observed={}, tracker={}",
            host.catalog_fault,
            host.observation_recovery.is_some(),
            host.observed,
            host.tracker.revision()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn selections(events: &[ServerEvent]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ViewSelected {
                request_id,
                attachment,
            } => Some((request_id.get(), *attachment)),
            _ => None,
        })
        .collect()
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
    for _ in 0..3 {
        fixture.host.advance_view_selection();
    }
    let done = fixture.drain();
    assert_eq!(selections(&done), [(500, 2)]);
    assert!(errors(&done, 500).is_empty());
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
    fixture.select(504, 1).unwrap();
    let selected = fixture.drain();
    assert_eq!(selections(&selected), [(504, 1)]);
    assert_eq!(errors(&selected, 503), [ErrorCode::Busy]);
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
    // Timeout retires an already pending request before directory admission.
    // Keep real root grants, attachments and the native input controller, but
    // do not require the unrelated whole Default desktop to become quiescent.
    // Other selection tests still exercise actual catalog sealing and admission.
    let mut fixture = Fixture::with_catalog_observation(false);
    assert_eq!(fixture.host.observed, 0);
    assert!(fixture.host.announced.is_empty());
    assert_eq!(fixture.host.catalog.members.len(), 2);
    for target in &fixture.targets {
        target.validate().unwrap();
        assert_eq!(
            fixture.host.catalog.members[&target.id().value()]
                .target
                .id(),
            target.id()
        );
    }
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
