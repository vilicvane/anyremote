//! Real StartAppAudio dispatch, retained HWNDs, slots and worker retirement.
//! Only native capture and the catalog's transient observation are substituted.
//! Windows remain hidden on Default because selection owns an InputController;
//! no controller is reset, activated, or sent input, and no device is opened.
use super::*;
use anyremote_session::audio::AudioProfile;
use std::sync::mpsc as channel;
use windows::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};

fn isolated(name: &str) -> bool {
    native_test_desktop::isolated(&format!(
        "runtime::cleanup::tests::audio_authority_tests::start::{name}"
    ))
}

struct Fixture {
    host: Runtime,
    controls: mpsc::Receiver<Outbound>,
    packets: mpsc::Receiver<crate::audio::Delivery>,
    starts: channel::Receiver<crate::audio::TestCapture>,
    connection: u64,
    targets: [TrackedWindow; 2],
    windows: [Window; 2],
    _apartment: native::Apartment,
}

impl Fixture {
    fn new() -> Self {
        let apartment = native::Apartment::new().unwrap();
        let windows = [Window::new(), Window::new()];
        let (mut host, controls, packets, connection, attachment, a) = host(&windows[0]);
        assert_eq!(attachment, 1);
        let identity = host
            .state
            .attachment(connection, attachment)
            .unwrap()
            .clone();
        let family = host.catalog.family(a.id().value()).unwrap();
        let previous = a.snapshot().unwrap();
        let stream =
            WindowStream::new(identity.clone(), &a, &family, host.worker.clone(), false).unwrap();
        host.active = Some(ActiveAttachment {
            identity,
            view: ViewResources::Window(Box::new(WindowView {
                input: InputController::new(a.clone()).unwrap(),
                drag_visual_press: None,
                pending_thread_drag: None,
                deferred_close_retirement: None,
                input_epoch_floor: 0,
                target: a.clone(),
                previous,
                family_foreground: false,
                stream,
            })),
        });
        host.media_routes.bind(attachment, &host.worker).unwrap();
        host.media_routes
            .add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
        let b = host.tracker.track(windows[1].0.unwrap()).unwrap();
        host.catalog.authorize(b.clone(), false).unwrap();
        host.attach_window(connection, RequestId::new(690).unwrap(), b.id().value())
            .unwrap();
        assert_ne!(
            host.catalog.members[&a.id().value()].app_id,
            host.catalog.members[&b.id().value()].app_id
        );
        let starts = host.audio.test_starts();
        let mut fixture = Self {
            host,
            controls,
            packets,
            starts,
            connection,
            targets: [a, b],
            windows,
            _apartment: apartment,
        };
        fixture.drain();
        fixture.pending_observation();
        fixture
    }

    fn pending_observation(&mut self) {
        self.host.observation_recovery = Some(ObservationRecovery::new(Instant::now()));
        self.host.observed = self.host.tracker.revision().saturating_sub(1);
    }

    fn recovered(&mut self) {
        self.resume_observation(self.host.tracker.revision());
    }

    fn resume_observation(&mut self, mut observed: u64) {
        self.host.observation_recovery = None;
        loop {
            self.host.observed = observed;
            self.host.advance_audio();
            let Some(deadline) = self.host.audio_start_deadline() else {
                return;
            };
            // A hook can advance the tracker after the substituted observation
            // was sealed. Resume on that event, retaining the original request
            // and deadline; a real admission failure already removed the request.
            observed = self
                .host
                .tracker
                .wait_for_change(
                    observed,
                    Some(deadline.saturating_duration_since(Instant::now())),
                )
                .unwrap();
        }
    }

    fn request(&mut self, id: u64, command: Command) {
        self.host.message(Message::Control {
            connection: self.connection,
            request: ControlRequest {
                id: RequestId::new(id).unwrap(),
                command,
            },
        });
    }

    fn start(&mut self, id: u64, attachment: u64) {
        self.request(
            id,
            Command::StartAppAudio {
                attachment,
                profile: AudioProfile::Pcm,
            },
        );
    }

    fn drain(&mut self) -> Vec<ServerEvent> {
        std::iter::from_fn(|| self.controls.try_recv().ok())
            .map(|event| match event {
                Outbound::Control(event) | Outbound::Input(event) => event,
            })
            .collect()
    }

    fn assert_no_worker(&self) {
        assert!(
            self.starts.try_recv().is_err(),
            "native capture was constructed"
        );
        assert!(self.host.audio.is_empty());
        assert!(self.packets.is_empty());
    }

    fn assert_hidden(&self) {
        assert!(self.host.activation.is_none());
        for (window, target) in self.windows.iter().zip(&self.targets) {
            if window.0.is_some() {
                let current = target.snapshot().unwrap();
                assert!(!current.visible && !current.foreground);
            }
        }
        if let Some(active) = &self.host.active {
            let input = active.input_snapshot().unwrap();
            assert!(
                !input.keyboard.synchronized
                    && input.keyboard.pressed.is_empty()
                    && input.buttons.is_empty()
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.host.cancel_audio_all();
        while let Ok(capture) = self.starts.try_recv() {
            capture.finish();
        }
        for handle in self.host.audio.wait_handles().into_iter().skip(1) {
            // SAFETY: the original slot retains each exact no-device test worker.
            // Its TestCapture control has been dropped or explicitly finished.
            assert_eq!(unsafe { WaitForSingleObject(handle, 1000) }, WAIT_OBJECT_0);
        }
        self.host.advance_audio();
        self.host.disconnect(self.connection);
    }
}

fn errors(events: &[ServerEvent], id: u64) -> Vec<ErrorCode> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Error {
                request_id, error, ..
            } if request_id.get() == id => Some(error.code),
            _ => None,
        })
        .collect()
}

fn starts(events: &[ServerEvent]) -> Vec<(u64, u64, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::AppAudioStarted {
                request_id,
                attachment,
                generation,
                ..
            } => Some((request_id.get(), *attachment, *generation)),
            _ => None,
        })
        .collect()
}

#[test]
fn full_start_waits_for_catalog_then_constructs_and_announces_exactly_one_route() {
    if isolated("full_start_waits_for_catalog_then_constructs_and_announces_exactly_one_route") {
        return;
    }
    let mut fixture = Fixture::new();
    let input_before = fixture
        .host
        .active
        .as_ref()
        .unwrap()
        .input_snapshot()
        .unwrap();
    fixture.start(700, 1);
    for _ in 0..3 {
        fixture.host.advance_audio();
    }
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    assert!(fixture.host.observation_recovery.is_some());
    fixture.assert_no_worker();
    assert!(fixture.drain().is_empty());
    fixture.recovered();
    let capture = fixture.starts.try_recv().unwrap();
    assert_eq!(capture.request.get(), 700);
    assert_eq!(
        (
            capture.scope.connection,
            capture.scope.attachment,
            capture.scope.generation,
            capture.scope.profile
        ),
        (fixture.connection, 1, 1, AudioProfile::Pcm)
    );
    assert_eq!(capture.target.id(), fixture.targets[0].id());
    assert!(fixture.host.pending_audio_starts.is_empty());
    assert!(
        fixture.drain().is_empty(),
        "construction is not native readiness"
    );
    capture.ready();
    capture.publish(1);
    for _ in 0..3 {
        fixture.host.advance_audio();
    }
    let started = fixture.drain();
    assert_eq!(starts(&started), [(700, 1, capture.scope.generation)]);
    assert!(errors(&started, 700).is_empty());
    assert!(fixture.starts.try_recv().is_err());
    let delivered = fixture.packets.try_recv().unwrap();
    assert!(*delivered.allowed.borrow());
    assert_eq!(
        fixture
            .host
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap(),
        input_before
    );
    fixture.request(
        701,
        Command::StopAppAudio {
            attachment: 1,
            generation: capture.scope.generation,
        },
    );
    assert!(!*delivered.allowed.borrow());
    fixture.host.advance_audio();
    assert!(!fixture.host.audio.is_empty());
    assert!(
        fixture.drain().is_empty(),
        "Stop must retain the actual worker"
    );
    capture.finish();
    fixture.host.advance_audio();
    let ended = fixture.drain();
    assert!(
        matches!(ended.as_slice(), [ServerEvent::AppAudioStopped { request_id: Some(id), attachment: 1, generation, reason: None }] if id.get()==701 && *generation==capture.scope.generation)
    );
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn pending_start_is_cancelled_by_scope_loss_before_any_native_worker() {
    if isolated("pending_start_is_cancelled_by_scope_loss_before_any_native_worker") {
        return;
    }
    for cause in 0..6 {
        let mut fixture = Fixture::new();
        fixture.start(710, 1);
        assert_eq!(fixture.host.pending_audio_starts.len(), 1);
        match cause {
            0 => fixture.windows[0].close(),
            1 => {
                fixture
                    .host
                    .authority
                    .revoke(anyremote_session::WindowsSessionReason::ExplicitReturn)
                    .unwrap();
            }
            2 => {
                fixture.host.retire(fixture.connection, 1).unwrap();
            }
            3 => fixture.host.message(Message::Disconnect {
                connection: fixture.connection,
            }),
            4 => fixture.host.app_audio = false,
            5 => {
                fixture
                    .host
                    .catalog
                    .members
                    .get_mut(&fixture.targets[0].id().value())
                    .unwrap()
                    .target = fixture.targets[1].clone()
            }
            _ => unreachable!(),
        }
        fixture.host.advance_audio();
        let rejected = fixture.drain();
        if cause == 3 {
            assert!(errors(&rejected, 710).is_empty());
        } else {
            assert_eq!(errors(&rejected, 710).len(), 1, "cause {cause}");
        }
        assert!(starts(&rejected).is_empty());
        assert!(fixture.host.pending_audio_starts.is_empty());
        fixture.recovered();
        for _ in 0..3 {
            fixture.host.advance_audio();
        }
        let late = fixture.drain();
        assert!(starts(&late).is_empty() && errors(&late, 710).is_empty());
        fixture.assert_no_worker();
    }
}

#[test]
fn switching_selected_view_keeps_background_mapped_audio_pending_and_active() {
    if isolated("switching_selected_view_keeps_background_mapped_audio_pending_and_active") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.start(720, 1);
    fixture
        .host
        .select_view(fixture.connection, RequestId::new(721).unwrap(), 2)
        .unwrap();
    // Switching focus to attachment 2 must NOT cancel mapped attachment 1's audio.
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    fixture.start(722, 2);
    assert_eq!(fixture.host.pending_audio_starts.len(), 2);
    fixture.recovered();
    let mut captures = vec![
        fixture.starts.try_recv().unwrap(),
        fixture.starts.try_recv().unwrap(),
    ];
    captures.sort_by_key(|c| c.scope.attachment);
    assert_eq!(
        captures
            .iter()
            .map(|c| (c.request.get(), c.scope.attachment))
            .collect::<Vec<_>>(),
        [(720, 1), (722, 2)]
    );
    for capture in &captures {
        capture.ready();
    }
    fixture.host.advance_audio();
    let events = fixture.drain();
    let mut started = starts(&events);
    started.sort_by_key(|s| s.1);
    assert_eq!(
        started,
        [
            (720, 1, captures[0].scope.generation),
            (722, 2, captures[1].scope.generation),
        ]
    );
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 2);
    fixture.host.cancel_audio_all();
    for capture in &captures {
        capture.finish();
    }
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn selection_waiting_on_text_keeps_background_audio_alive_while_deferring_focus() {
    if isolated("selection_waiting_on_text_keeps_background_audio_alive_while_deferring_focus") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.start(730, 1);
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, crate::text::pending_cleanup());
    fixture
        .host
        .state
        .claim_control(fixture.connection, 1)
        .unwrap();
    fixture
        .host
        .select_view(fixture.connection, RequestId::new(731).unwrap(), 2)
        .unwrap();
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    assert!(fixture.host.view_selection_deadline().is_some());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.recovered();
    let capture = fixture.starts.try_recv().unwrap();
    assert_eq!(capture.request.get(), 730);
    capture.ready();
    fixture.host.advance_audio();
    assert_eq!(
        starts(&fixture.drain()),
        [(730, 1, capture.scope.generation)]
    );
    fixture
        .host
        .text
        .set_cleanup_observation_for_test(1, CleanupResult::Complete);
    drive_pending_selection(&mut fixture.host);
    fixture.host.advance_audio();
    let completed = fixture.drain();
    assert!(errors(&completed, 731).is_empty(), "{completed:?}");
    assert_eq!(selections(&completed), [(731, 2)]);
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 2);
    fixture.host.cancel_audio_all();
    capture.finish();
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn pending_deadline_and_duplicates_finish_requests_without_replacing_the_original_scope() {
    if isolated(
        "pending_deadline_and_duplicates_finish_requests_without_replacing_the_original_scope",
    ) {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.start(740, 1);
    let deadline = fixture.host.audio_start_deadline();
    fixture.start(741, 1);
    assert_eq!(fixture.host.audio_start_deadline(), deadline);
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    let duplicates = fixture.drain();
    assert_eq!(errors(&duplicates, 741), [ErrorCode::Busy]);
    assert!(errors(&duplicates, 740).is_empty());
    fixture
        .host
        .expire_audio_start_for_test(fixture.connection, 1);
    for _ in 0..3 {
        fixture.host.advance_audio();
    }
    assert_eq!(errors(&fixture.drain(), 740), [ErrorCode::StaleGeometry]);
    fixture.recovered();
    assert!(fixture.drain().is_empty());
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn explicitly_requested_passive_neighbor_runs_concurrently_with_active_window_audio() {
    if isolated("explicitly_requested_passive_neighbor_runs_concurrently_with_active_window_audio")
    {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.start(750, 2);
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    fixture.recovered();
    let capture2 = fixture.starts.try_recv().unwrap();
    assert_eq!(capture2.scope.attachment, 2);
    assert_eq!(capture2.target.id(), fixture.targets[1].id());
    assert_ne!(capture2.target.id(), fixture.targets[0].id());
    // Starting attachment 1 while attachment 2 is active runs concurrently.
    fixture.start(751, 1);
    let capture1 = fixture.starts.try_recv().unwrap();
    assert_eq!(capture1.scope.attachment, 1);
    assert_eq!(capture1.target.id(), fixture.targets[0].id());
    // Duplicate start on attachment 2 while already active is rejected.
    fixture.start(752, 2);
    let duplicate = fixture.drain();
    assert_eq!(errors(&duplicate, 752).len(), 1);
    assert!(fixture.starts.try_recv().is_err());
    capture2.ready();
    capture1.ready();
    fixture.host.advance_audio();
    let mut started = starts(&fixture.drain());
    started.sort_by_key(|s| s.1);
    assert_eq!(
        started,
        [
            (751, 1, capture1.scope.generation),
            (750, 2, capture2.scope.generation),
        ]
    );
    fixture.host.cancel_audio_connection(fixture.connection);
    capture2.finish();
    capture1.finish();
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn a_native_event_after_observation_seal_delays_but_does_not_replace_audio_start() {
    if isolated("a_native_event_after_observation_seal_delays_but_does_not_replace_audio_start") {
        return;
    }
    let mut fixture = Fixture::new();
    let marker_window = Window::new();
    let marker = fixture
        .host
        .tracker
        .track(marker_window.0.unwrap())
        .unwrap();
    native_test_desktop::location_marker(&fixture.host.tracker, &marker);
    fixture.start(755, 2);
    let deadline = fixture.host.audio_start_deadline();
    fixture.host.observation_recovery = None;
    let sealed = fixture.host.tracker.revision();
    fixture.host.observed = sealed;
    native_test_desktop::location_marker(&fixture.host.tracker, &marker);
    assert!(fixture.host.tracker.revision() > sealed);
    fixture.host.advance_audio();
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    assert_eq!(fixture.host.audio_start_deadline(), deadline);
    fixture.assert_no_worker();
    assert!(fixture.drain().is_empty());

    fixture.resume_observation(sealed);
    let capture = fixture.starts.try_recv().unwrap();
    assert_eq!(capture.request.get(), 755);
    assert_eq!(capture.scope.attachment, 2);
    assert_eq!(capture.target.id(), fixture.targets[1].id());
    assert_eq!(fixture.host.active.as_ref().unwrap().identity.id, 1);
    assert!(fixture.starts.try_recv().is_err());
    capture.ready();
    fixture.host.advance_audio();
    assert_eq!(
        starts(&fixture.drain()),
        [(755, 2, capture.scope.generation)]
    );
    fixture.host.advance_audio();
    assert!(fixture.drain().is_empty());
    fixture.host.cancel_audio_all();
    capture.finish();
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn an_unsealed_revision_without_recovery_still_waits_before_constructing_capture() {
    if isolated("an_unsealed_revision_without_recovery_still_waits_before_constructing_capture") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.host.observation_recovery = None;
    assert_ne!(fixture.host.observed, fixture.host.tracker.revision());
    fixture.start(760, 1);
    for _ in 0..3 {
        fixture.host.advance_audio();
    }
    assert_eq!(fixture.host.pending_audio_starts.len(), 1);
    assert!(fixture.drain().is_empty());
    fixture.assert_no_worker();
    fixture.recovered();
    let capture = fixture.starts.try_recv().unwrap();
    assert_eq!(capture.request.get(), 760);
    assert_eq!(capture.target.id(), fixture.targets[0].id());
    capture.ready();
    fixture.host.advance_audio();
    assert_eq!(
        starts(&fixture.drain()),
        [(760, 1, capture.scope.generation)]
    );
    fixture.host.cancel_audio_all();
    capture.finish();
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn duplicate_pending_requests_cannot_replace_the_route_that_eventually_starts() {
    if isolated("duplicate_pending_requests_cannot_replace_the_route_that_eventually_starts") {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.start(770, 1);
    fixture.start(771, 1);
    let rejected = fixture.drain();
    assert_eq!(errors(&rejected, 771), [ErrorCode::Busy]);
    assert!(errors(&rejected, 770).is_empty());
    fixture.assert_no_worker();
    fixture.recovered();
    let capture = fixture.starts.try_recv().unwrap();
    assert_eq!(capture.request.get(), 770);
    assert_eq!((capture.scope.attachment, capture.scope.generation), (1, 1));
    assert_eq!(capture.target.id(), fixture.targets[0].id());
    assert!(fixture.starts.try_recv().is_err());
    capture.ready();
    for _ in 0..3 {
        fixture.host.advance_audio();
    }
    assert_eq!(
        starts(&fixture.drain()),
        [(770, 1, capture.scope.generation)]
    );
    fixture.host.cancel_audio_all();
    capture.finish();
    fixture.host.advance_audio();
    fixture.assert_no_worker();
    fixture.assert_hidden();
}

#[test]
fn audio_process_query_retains_the_exact_window_and_rejects_its_native_close() {
    if isolated("audio_process_query_retains_the_exact_window_and_rejects_its_native_close") {
        return;
    }
    // No InputController is required for this read-only native identity check.
    native_test_desktop::run(|| {
        let mut window = Window::new();
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0.unwrap()).unwrap();
        assert_eq!(
            crate::audio::native::process_id(&target).unwrap(),
            std::process::id()
        );
        window.close();
        assert!(crate::audio::native::process_id(&target).is_err());
    });
}
