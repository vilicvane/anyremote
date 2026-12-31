//! Attach admission through the real actor queue on a private non-input desktop.
//! A real passive WindowStream avoids granting an input controller on that desktop.
//! Only a single, strongly bound native read is made to report a transient conflict;
//! the subsequent wake and catalog observation use actual own-window WinEvents.
use super::*;
use anyremote_windows_control::Error;
use windows::core::w;

struct OwnWindow(HWND);

impl OwnWindow {
    fn new() -> Self {
        // SAFETY: hidden, nonactivating window owned by the private fixture UI
        // thread. No input desktop is switched or external window accessed.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("private attach observation fixture"),
                WS_OVERLAPPEDWINDOW,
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
        })
    }
}

impl Drop for OwnWindow {
    fn drop(&mut self) {
        // SAFETY: only this same-thread fixture HWND is destroyed.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn run(name: &str, body: impl FnOnce() + Send + 'static) {
    if native_test_desktop::isolated(&format!("{}::{name}", module_path!())) {
        return;
    }
    native_test_desktop::run(move || {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: only this new private UI thread opts out before WM_CREATE;
        // IME and input are not part of this actor admission regression.
        assert!(unsafe { ImmDisableIME(0) }.as_bool());
        body();
    });
}

fn pump() {
    // SAFETY: bounded dispatch of this private fixture thread's messages.
    unsafe {
        let mut message = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            DispatchMessageW(&message);
        }
    }
}

fn authorize_own(host: &mut Runtime, marker: &TrackedWindow, target: &TrackedWindow) {
    let deadline = Instant::now() + Duration::from_secs(2);
    native_test_desktop::location_marker(&host.tracker, marker);
    loop {
        let revision = host.tracker.revision();
        match host.catalog.authorize(target.clone(), false) {
            Ok(()) => {
                assert_eq!(
                    host.catalog.members[&target.id().value()].target.id(),
                    target.id()
                );
                return;
            }
            Err(error) if matches!(error.downcast_ref(), Some(Error::StateChanged)) => {}
            Err(error) => panic!("own fixture grant failed: {error:#}"),
        }
        // Creation can still deliver another native hint during authorize's
        // first, read-only snapshot. Keep the retained strong target and wait
        // on its tracker; never replay the Attach under test or change its clock.
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "own fixture grant did not stabilize");
        host.tracker
            .wait_for_change(revision, Some(remaining))
            .unwrap();
    }
}

struct Fixture {
    host: Runtime,
    events: mpsc::Receiver<Outbound>,
    connection: u64,
    targets: [TrackedWindow; 2],
    marker: TrackedWindow,
    passive_worker: Rc<RefCell<MediaProcess>>,
    attach_worker: Rc<RefCell<MediaProcess>>,
    // Native resources outlive every Runtime/stream/tracker reference.
    windows: [Option<OwnWindow>; 2],
    _marker_window: OwnWindow,
    _apartment: native::Apartment,
    _dpi: native::PhysicalPixels,
}

impl Fixture {
    fn new() -> Self {
        let apartment = native::Apartment::new().unwrap();
        let dpi = native::PhysicalPixels::new().unwrap();
        let windows = [Some(OwnWindow::new()), Some(OwnWindow::new())];
        let marker_window = OwnWindow::new();
        let (mut host, peer, _, _) = broker_runtime(false, false);
        host.input_broker.take();
        drop(peer);
        host.state = SessionState::new(1).unwrap();
        let connection = host
            .state
            .connect("private attach observer".into())
            .unwrap();
        let (sender, events) = mpsc::channel(128);
        host.clients.get_mut(&connection).unwrap().events = sender.into();
        let targets = windows
            .each_ref()
            .map(|window| host.tracker.track(window.as_ref().unwrap().0).unwrap());
        let marker = host.tracker.track(marker_window.0).unwrap();
        for target in &targets {
            authorize_own(&mut host, &marker, target);
        }
        native_test_desktop::location_marker(&host.tracker, &marker);
        let passive_worker = host.worker.clone();
        let attach_worker = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
        host.media_routes.add_test_worker(attach_worker.clone());
        let mut fixture = Self {
            host,
            events,
            connection,
            targets,
            marker,
            passive_worker,
            attach_worker,
            windows,
            _marker_window: marker_window,
            _apartment: apartment,
            _dpi: dpi,
        };
        fixture.seal();
        let target = &fixture.targets[0];
        let member = &fixture.host.catalog.members[&target.id().value()];
        let identity = fixture
            .host
            .state
            .attach(
                connection,
                ViewTarget::Window {
                    app_id: member.app_id,
                    window_id: target.id().value(),
                },
            )
            .unwrap();
        assert_eq!(identity.id, 1);
        let members = fixture.host.catalog.family(target.id().value()).unwrap();
        let stream = WindowStream::new(
            identity.clone(),
            target,
            &members,
            fixture.passive_worker.clone(),
            false,
        )
        .unwrap();
        fixture
            .host
            .media_routes
            .bind(identity.id, &fixture.passive_worker)
            .unwrap();
        let passive =
            parallel_views::Passive::new_for_test(identity, target.clone(), stream).unwrap();
        fixture.host.parallel.parked.insert(1, passive);
        fixture.host.state.clear_selection(connection).unwrap();
        fixture.drain();
        fixture.assert_no_new_attachment();
        fixture
    }

    fn seal(&mut self) {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            pump();
            self.host.observe();
            assert!(
                self.host.catalog_fault.is_none(),
                "{:?}",
                self.host.catalog_fault
            );
            if self.host.check_observed().is_ok() {
                return;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "private catalog did not seal");
            let revision = self.host.tracker.revision();
            self.host
                .tracker
                .wait_for_change(revision, Some(remaining.min(Duration::from_millis(10))))
                .unwrap();
        }
    }

    fn request(&mut self, request: u64, command: Command) {
        self.host.message(Message::Control {
            connection: self.connection,
            request: ControlRequest {
                id: RequestId::new(request).unwrap(),
                command,
            },
        });
    }

    fn drain(&mut self) -> Vec<ServerEvent> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .map(|event| match event {
                Outbound::Control(event) | Outbound::Input(event) => event,
            })
            .collect()
    }

    fn assert_no_new_attachment(&self) {
        let state = self.host.state.snapshot();
        assert_eq!(state.attachments.len(), 1);
        assert_eq!(state.attachments[0].id, 1);
        assert_eq!(state.lease, LeaseState::Available);
        assert!(self.host.active.is_none());
        assert!(self.host.activation.is_none());
        assert_eq!(self.host.view_count(), 1);
        assert!(self.host.media_routes.worker(2).is_none());
        assert!(Rc::ptr_eq(
            &self.host.media_routes.worker(1).unwrap(),
            &self.passive_worker
        ));
    }

    fn native_wake(&self) {
        native_test_desktop::location_marker(&self.host.tracker, &self.marker);
    }

    fn advance(&mut self) {
        pump();
        self.host.observe();
        self.host.advance_window_attaches();
    }

    fn defer(&mut self, request: u64) -> Instant {
        self.targets[1].validate().unwrap();
        let _conflict = parallel_views::conflict_once_for_test(self.targets[1].id());
        self.request(
            request,
            Command::Attach {
                window_id: self.targets[1].id().value(),
            },
        );
        assert!(terminal(&self.drain(), request).is_empty());
        assert_eq!(self.host.pending_attaches.len(), 1);
        self.assert_no_new_attachment();
        self.host.window_attach_deadline().unwrap()
    }

    fn assert_attached_once(&mut self, request: u64) {
        let events = self.drain();
        let replies = terminal(&events, request);
        let [
            ServerEvent::Attached {
                attachment,
                view: ViewInfo::Window(window),
                selected,
                ..
            },
        ] = replies.as_slice()
        else {
            panic!("expected exactly one successful original reply: {events:?}");
        };
        assert_eq!(attachment.id, 2);
        assert_eq!(attachment.connection_id, self.connection);
        assert_eq!(
            attachment.target.window_id(),
            Some(self.targets[1].id().value())
        );
        assert_eq!(window.window_id, self.targets[1].id().value());
        assert!(!selected);
        assert_eq!(self.host.state.snapshot().attachments.len(), 2);
        assert_eq!(self.host.state.snapshot().lease, LeaseState::Available);
        assert!(self.host.active.is_none());
        assert!(self.host.activation.is_none());
        assert!(self.host.pending_attaches.is_empty());
        assert!(Rc::ptr_eq(
            &self.host.media_routes.worker(1).unwrap(),
            &self.passive_worker
        ));
        assert!(Rc::ptr_eq(
            &self.host.media_routes.worker(2).unwrap(),
            &self.attach_worker
        ));
        assert!(self.host.media_routes.worker(3).is_none());
        assert!(self.host.parallel.parked.contains_key(&2));
        for _ in 0..2 {
            self.native_wake();
            self.advance();
        }
        assert!(terminal(&self.drain(), request).is_empty());
        assert_eq!(self.host.state.snapshot().attachments.len(), 2);
        assert!(self.host.media_routes.worker(3).is_none());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.host.disconnect(self.connection);
    }
}

fn terminal(events: &[ServerEvent], request: u64) -> Vec<&ServerEvent> {
    events
        .iter()
        .filter(|event| match event {
            ServerEvent::Attached { request_id, .. } | ServerEvent::Error { request_id, .. } => {
                request_id.get() == request
            }
            _ => false,
        })
        .collect()
}

#[test]
fn original_attach_waits_for_native_observation_and_commits_resources_once() {
    run(
        "original_attach_waits_for_native_observation_and_commits_resources_once",
        || {
            let mut fixture = Fixture::new();
            let original = fixture.targets[1].id();
            let deadline = fixture.defer(900);
            for _ in 0..3 {
                fixture.host.advance_window_attaches();
            }
            assert_eq!(fixture.host.window_attach_deadline(), Some(deadline));
            assert!(terminal(&fixture.drain(), 900).is_empty());
            fixture.assert_no_new_attachment();
            // A delivered real native hint alone is not a committed observation.
            fixture.native_wake();
            fixture.host.advance_window_attaches();
            assert!(terminal(&fixture.drain(), 900).is_empty());
            fixture.assert_no_new_attachment();
            fixture.seal();
            fixture.host.advance_window_attaches();
            assert_eq!(fixture.targets[1].id(), original);
            fixture.targets[1].validate().unwrap();
            fixture.assert_attached_once(900);
        },
    );
}

#[test]
fn same_strong_root_is_remeasured_after_its_own_native_geometry_change() {
    run(
        "same_strong_root_is_remeasured_after_its_own_native_geometry_change",
        || {
            let mut fixture = Fixture::new();
            let before = fixture.targets[1].snapshot().unwrap();
            fixture.defer(901);
            // SAFETY: move/resize only our hidden window on the private desktop.
            unsafe {
                SetWindowPos(
                    fixture.targets[1].hwnd(),
                    None,
                    70,
                    90,
                    370,
                    220,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                )
                .unwrap();
            }
            fixture.native_wake();
            fixture.seal();
            let after = fixture.targets[1].snapshot().unwrap();
            assert_eq!(after.id, before.id);
            assert_ne!(after.window, before.window);
            let expected = fixture.host.info(&fixture.targets[1], &after).unwrap();
            fixture.host.advance_window_attaches();
            let events = fixture.drain();
            let replies = terminal(&events, 901);
            assert!(
                matches!(replies.as_slice(), [ServerEvent::Attached { attachment, view: ViewInfo::Window(window), .. }]
            if attachment.id == 2 && *window == expected),
                "{events:?}"
            );
            assert_eq!(fixture.host.state.snapshot().attachments.len(), 2);
            assert!(fixture.host.media_routes.worker(2).is_some());
            assert!(fixture.host.pending_attaches.is_empty());
        },
    );
}

#[test]
fn replacement_window_open_waits_for_the_existing_viewport() {
    run(
        "replacement_window_open_waits_for_the_existing_viewport",
        || {
            let mut fixture = Fixture::new();
            fixture
                .host
                .viewport
                .await_test_frame(fixture.connection, 1);
            fixture.request(
                980,
                Command::Attach {
                    window_id: fixture.targets[1].id().value(),
                },
            );
            for _ in 0..2 {
                fixture.host.advance_window_attaches();
                assert!(terminal(&fixture.drain(), 980).is_empty());
                fixture.assert_no_new_attachment();
            }
            fixture.host.viewport = Default::default();
            fixture.seal();
            fixture.host.advance_window_attaches();
            fixture.assert_attached_once(980);
        },
    );
}

#[derive(Debug, Clone, Copy)]
enum End {
    CloseAndReplace,
    Authority,
    Desktop,
    Disconnect,
    Expire,
}

#[test]
fn pending_attach_never_adopts_a_replacement_or_outlives_its_scope() {
    run(
        "pending_attach_never_adopts_a_replacement_or_outlives_its_scope",
        || {
            for end in [
                End::CloseAndReplace,
                End::Authority,
                End::Desktop,
                End::Disconnect,
                End::Expire,
            ] {
                let mut fixture = Fixture::new();
                fixture.defer(902);
                let replacement;
                let expected = match end {
                    End::CloseAndReplace => {
                        drop(fixture.windows[1].take());
                        assert!(matches!(
                            fixture.targets[1].validate(),
                            Err(Error::StaleTarget)
                        ));
                        replacement = Some(OwnWindow::new());
                        let next = fixture
                            .host
                            .tracker
                            .track(replacement.as_ref().unwrap().0)
                            .unwrap();
                        assert_ne!(next.id(), fixture.targets[1].id());
                        authorize_own(&mut fixture.host, &fixture.marker, &next);
                        // Ordinary wakes deliberately do not resample every
                        // retained HWND. Confirm closure through real discovery
                        // before the cached membership check rejects admission.
                        fixture.native_wake();
                        fixture.seal();
                        assert!(
                            !fixture
                                .host
                                .catalog
                                .members
                                .contains_key(&fixture.targets[1].id().value())
                        );
                        Some(ErrorCode::SourceClosed)
                    }
                    End::Authority => {
                        fixture
                            .host
                            .authority
                            .revoke(anyremote_session::WindowsSessionReason::ExplicitReturn)
                            .unwrap();
                        replacement = None;
                        Some(ErrorCode::SessionUnavailable)
                    }
                    End::Desktop => {
                        fixture
                            .host
                            .input_desktop
                            .test_set_state(anyremote_session::InputDesktopState::Unknown);
                        fixture.host.observe_input_desktop(false).unwrap();
                        replacement = None;
                        Some(ErrorCode::SessionUnavailable)
                    }
                    End::Disconnect => {
                        fixture.host.message(Message::Disconnect {
                            connection: fixture.connection,
                        });
                        replacement = None;
                        None
                    }
                    End::Expire => {
                        fixture
                            .host
                            .expire_window_attaches_for_test(fixture.connection);
                        replacement = None;
                        Some(ErrorCode::StaleGeometry)
                    }
                };
                // Cached scope/expiry checks need no further native read; the
                // close case above has already committed its real discovery.
                fixture.host.advance_window_attaches();
                let events = fixture.drain();
                let replies = terminal(&events, 902);
                match expected {
                    Some(code) => assert!(
                        matches!(replies.as_slice(), [ServerEvent::Error { attachment: None, error, .. }] if error.code == code),
                        "{end:?}: {events:?}"
                    ),
                    None => assert!(
                        replies.is_empty(),
                        "disconnected peer received a reply: {events:?}"
                    ),
                }
                assert!(fixture.host.pending_attaches.is_empty(), "{end:?}");
                assert!(
                    !fixture
                        .host
                        .state
                        .snapshot()
                        .attachments
                        .iter()
                        .any(|a| a.target.window_id() == Some(fixture.targets[1].id().value()))
                );
                assert!(fixture.host.media_routes.worker(2).is_none());
                for _ in 0..2 {
                    fixture.native_wake();
                    fixture.advance();
                }
                assert!(terminal(&fixture.drain(), 902).is_empty(), "{end:?}");
                assert!(fixture.host.media_routes.worker(2).is_none());
                drop(replacement);
            }
        },
    );
}

#[test]
fn duplicate_pending_requests_do_not_allocate_another_view_or_reset_the_deadline() {
    run(
        "duplicate_pending_requests_do_not_allocate_another_view_or_reset_the_deadline",
        || {
            let mut fixture = Fixture::new();
            let deadline = fixture.defer(903);
            let command = Command::Attach {
                window_id: fixture.targets[1].id().value(),
            };
            fixture.request(903, command.clone());
            assert!(terminal(&fixture.drain(), 903).is_empty());
            fixture.request(904, command);
            let events = fixture.drain();
            assert!(
                matches!(terminal(&events, 904).as_slice(), [ServerEvent::Error { error, attachment: None, .. }] if error.code == ErrorCode::Busy),
                "{events:?}"
            );
            assert_eq!(fixture.host.window_attach_deadline(), Some(deadline));
            assert_eq!(fixture.host.pending_attaches.len(), 1);
            fixture.assert_no_new_attachment();
            fixture.native_wake();
            fixture.seal();
            fixture.host.advance_window_attaches();
            fixture.assert_attached_once(903);
        },
    );
}

#[test]
fn a_failure_after_commit_starts_is_terminal_and_never_recreates_resources() {
    run(
        "a_failure_after_commit_starts_is_terminal_and_never_recreates_resources",
        || {
            let mut fixture = Fixture::new();
            // Stop only the real inert fixture media subprocess. Admission still
            // reads a live strong root; WindowStream::new fails after state.attach.
            fixture.attach_worker.borrow_mut().shutdown().unwrap();
            fixture.request(
                905,
                Command::Attach {
                    window_id: fixture.targets[1].id().value(),
                },
            );
            let events = fixture.drain();
            assert!(
                matches!(
                    terminal(&events, 905).as_slice(),
                    [ServerEvent::Error {
                        attachment: None,
                        ..
                    }]
                ),
                "{events:?}"
            );
            assert!(fixture.host.pending_attaches.is_empty());
            fixture.assert_no_new_attachment();
            for _ in 0..3 {
                fixture.native_wake();
                fixture.advance();
            }
            assert!(terminal(&fixture.drain(), 905).is_empty());
            fixture.assert_no_new_attachment();
        },
    );
}

#[test]
fn distinct_roots_finish_in_original_fifo_order_with_one_resource_each() {
    run(
        "distinct_roots_finish_in_original_fifo_order_with_one_resource_each",
        || {
            // Declare the extra window before the Runtime so native ownership
            // outlives both actual streams, including assertion failure unwind.
            let extra_window = OwnWindow::new();
            let mut fixture = Fixture::new();
            let extra = fixture.host.tracker.track(extra_window.0).unwrap();
            authorize_own(&mut fixture.host, &fixture.marker, &extra);
            let extra_worker = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
            fixture
                .host
                .media_routes
                .add_test_worker(extra_worker.clone());
            fixture.native_wake();
            fixture.seal();
            fixture.drain();
            let deadline = fixture.defer(906);
            fixture.request(
                907,
                Command::Attach {
                    window_id: extra.id().value(),
                },
            );
            let waiting = fixture.drain();
            assert!(terminal(&waiting, 906).is_empty());
            assert!(terminal(&waiting, 907).is_empty());
            assert_eq!(fixture.host.pending_attaches.len(), 2);
            assert_eq!(fixture.host.window_attach_deadline(), Some(deadline));
            fixture.assert_no_new_attachment();
            assert!(fixture.host.media_routes.worker(3).is_none());

            fixture.native_wake();
            fixture.seal();
            fixture.host.advance_window_attaches();
            let events = fixture.drain();
            let replies: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    ServerEvent::Attached {
                        request_id,
                        attachment,
                        selected,
                        ..
                    } => {
                        assert!(!selected);
                        Some((
                            request_id.get(),
                            attachment.id,
                            attachment.target.window_id().unwrap(),
                        ))
                    }
                    ServerEvent::Error { request_id, .. }
                        if [906, 907].contains(&request_id.get()) =>
                    {
                        panic!("queued Attach failed: {event:?}")
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                replies,
                [
                    (906, 2, fixture.targets[1].id().value()),
                    (907, 3, extra.id().value())
                ]
            );
            assert!(fixture.host.pending_attaches.is_empty());
            assert_eq!(fixture.host.state.snapshot().attachments.len(), 3);
            assert!(Rc::ptr_eq(
                &fixture.host.media_routes.worker(2).unwrap(),
                &fixture.attach_worker
            ));
            assert!(Rc::ptr_eq(
                &fixture.host.media_routes.worker(3).unwrap(),
                &extra_worker
            ));
            assert!(fixture.host.media_routes.worker(4).is_none());
            for _ in 0..2 {
                fixture.native_wake();
                fixture.advance();
            }
            let later = fixture.drain();
            assert!(terminal(&later, 906).is_empty());
            assert!(terminal(&later, 907).is_empty());
            assert_eq!(fixture.host.state.snapshot().attachments.len(), 3);
            assert!(fixture.host.media_routes.worker(4).is_none());
        },
    );
}

#[test]
fn initial_catalog_gate_retains_the_request_until_a_fresh_native_seal() {
    run(
        "initial_catalog_gate_retains_the_request_until_a_fresh_native_seal",
        || {
            let mut fixture = Fixture::new();
            fixture.native_wake();
            let marker = fixture.marker.clone();
            let requested = fixture.targets[1].id();
            // This one test substitutes only the initial observation callback.
            // Actual discovery completes before a real delivered native hint;
            // the production final check, not an injected ErrorCode, fails.
            fixture
                .host
                .request_window_attach_with_observation(
                    fixture.connection,
                    RequestId::new(908).unwrap(),
                    requested.value(),
                    |host| {
                        host.observe_with(|tracker| {
                            let desktop = tracker.discover()?;
                            native_test_desktop::location_marker(tracker, &marker);
                            Ok(desktop)
                        });
                        assert!(host.catalog_fault.is_none());
                        assert!(host.observation_recovery.is_none());
                        assert!(host.observed < host.tracker.revision());
                        let outcome = host.check_observed();
                        assert!(matches!(
                            outcome.as_ref().unwrap_err().downcast_ref(),
                            Some(Error::StateChanged)
                        ));
                        outcome
                    },
                )
                .unwrap();
            fixture.targets[1].validate().unwrap();
            assert!(terminal(&fixture.drain(), 908).is_empty());
            assert_eq!(fixture.host.pending_attaches.len(), 1);
            fixture.assert_no_new_attachment();
            let deadline = fixture.host.window_attach_deadline();
            for _ in 0..2 {
                fixture.host.advance_window_attaches();
            }
            assert_eq!(fixture.host.window_attach_deadline(), deadline);
            assert!(terminal(&fixture.drain(), 908).is_empty());
            fixture.native_wake();
            fixture.seal();
            fixture.host.advance_window_attaches();
            fixture.assert_attached_once(908);
        },
    );
}

#[test]
fn a_new_fifo_view_cannot_keep_an_older_pending_intent_alive() {
    run(
        "a_new_fifo_view_cannot_keep_an_older_pending_intent_alive",
        || {
            let extra_window = OwnWindow::new();
            let mut fixture = Fixture::new();
            let extra = fixture.host.tracker.track(extra_window.0).unwrap();
            authorize_own(&mut fixture.host, &fixture.marker, &extra);
            fixture.native_wake();
            fixture.seal();
            fixture.drain();
            fixture.defer(909);
            fixture.request(
                910,
                Command::Attach {
                    window_id: extra.id().value(),
                },
            );
            assert_eq!(fixture.host.pending_attaches.len(), 2);
            assert!(terminal(&fixture.drain(), 910).is_empty());

            // The first real queued request creates view 2. The second has a
            // distinct read conflict and still owns only the original view-1
            // context, not the first request's newly created passive resource.
            let _conflict = parallel_views::conflict_once_for_test(extra.id());
            fixture.native_wake();
            fixture.seal();
            fixture.host.advance_window_attaches();
            let events = fixture.drain();
            assert!(
                matches!(terminal(&events, 909).as_slice(),
                [ServerEvent::Attached { attachment, selected: false, .. }] if attachment.id == 2),
                "{events:?}"
            );
            assert!(terminal(&events, 910).is_empty());
            assert_eq!(fixture.host.pending_attaches.len(), 1);
            assert_eq!(fixture.host.state.snapshot().attachments.len(), 2);
            assert!(fixture.host.media_routes.worker(2).is_some());
            assert!(fixture.host.media_routes.worker(3).is_none());

            fixture.request(911, Command::Detach { attachment: 1 });
            fixture.host.advance_window_attaches();
            let events = fixture.drain();
            assert!(events.iter().any(|event| matches!(event,
                ServerEvent::Detached { request_id, attachment: 1, cleanup: CleanupResult::Complete }
                    if request_id.get() == 911)), "{events:?}");
            assert!(
                matches!(terminal(&events, 910).as_slice(),
                [ServerEvent::Error { attachment: None, error, .. }]
                    if error.code == ErrorCode::StaleAttachment),
                "{events:?}"
            );
            assert!(fixture.host.pending_attaches.is_empty());
            let views = fixture.host.state.snapshot().attachments;
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].id, 2);
            assert!(fixture.host.media_routes.worker(1).is_none());
            assert!(Rc::ptr_eq(
                &fixture.host.media_routes.worker(2).unwrap(),
                &fixture.attach_worker
            ));
            for _ in 0..2 {
                fixture.native_wake();
                fixture.advance();
            }
            assert!(terminal(&fixture.drain(), 910).is_empty());
            assert!(fixture.host.media_routes.worker(3).is_none());
            extra.validate().unwrap();
        },
    );
}

#[test]
fn same_peer_reconnect_evicts_stale_views_and_preserves_other_peers() {
    run(
        "same_peer_reconnect_evicts_stale_views_and_preserves_other_peers",
        || {
            let mut fixture = Fixture::new();
            let old_conn = fixture.connection;
            let root_id = fixture.targets[0].id().value();
            fixture.host.clients.get_mut(&old_conn).unwrap().peer = "peer-alpha".into();
            assert!(fixture.host.check_window_attach(root_id).is_err());

            // A different peer does NOT evict `old_conn` or its views.
            let (other_tx, _other_rx) = mpsc::channel(64);
            let (other_reply, mut other_res) = oneshot::channel();
            fixture.host.message(Message::Connect {
                peer: "peer-beta".into(),
                events: other_tx.into(),
                media: mpsc::channel(1).0,
                persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                audio: mpsc::channel(1).0,
                audio_datagram: None,
                microphone: tokio::sync::watch::channel(None).0,
                cancellation: Cancellation::new().unwrap(),
                telemetry: None,
                result: other_reply,
            });
            let (other_conn, other_superseded) = other_res.try_recv().unwrap();
            assert!(other_superseded.is_empty());
            assert!(fixture.host.clients.contains_key(&old_conn));
            assert!(fixture.host.clients.contains_key(&other_conn));
            assert_eq!(fixture.host.state.snapshot().attachments.len(), 1);

            // Reconnecting with the exact same peer immediately evicts `old_conn`,
            // retires its views, and unlocks the window for immediate attach.
            let (new_tx, mut new_rx) = mpsc::channel(64);
            let (new_reply, mut new_res) = oneshot::channel();
            fixture.host.message(Message::Connect {
                peer: "peer-alpha".into(),
                events: new_tx.into(),
                media: mpsc::channel(1).0,
                persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                audio: mpsc::channel(1).0,
                audio_datagram: None,
                microphone: tokio::sync::watch::channel(None).0,
                cancellation: Cancellation::new().unwrap(),
                telemetry: None,
                result: new_reply,
            });
            let (new_conn, superseded) = new_res.try_recv().unwrap();
            assert_eq!(superseded, vec![old_conn]);
            assert!(!fixture.host.clients.contains_key(&old_conn));
            assert!(fixture.host.clients.contains_key(&new_conn));
            assert!(fixture.host.clients.contains_key(&other_conn));
            assert!(fixture.host.parallel.parked.is_empty());
            assert!(fixture.host.state.snapshot().attachments.is_empty());
            assert!(fixture.host.check_window_attach(root_id).is_ok());

            // Late Message::Disconnect from the evicted old task is an idempotent no-op.
            fixture.host.message(Message::Disconnect {
                connection: old_conn,
            });
            assert!(fixture.host.clients.contains_key(&new_conn));
            let welcome = std::iter::from_fn(|| new_rx.try_recv().ok())
                .any(|out| matches!(out, Outbound::Control(ServerEvent::Welcome { connection_id, .. }) if connection_id == new_conn));
            assert!(welcome);
        },
    );
}

struct DesktopRootWindow(HWND);

impl DesktopRootWindow {
    fn new(title: &str) -> Self {
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: top-level window on the isolated private non-input test desktop.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                windows::core::PCWSTR(wide.as_ptr()),
                WS_OVERLAPPEDWINDOW,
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
        };
        // SAFETY: isolated on private non-input test desktop; never touches live user desktop.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        pump();
        Self(hwnd)
    }
}

impl Drop for DesktopRootWindow {
    fn drop(&mut self) {
        // SAFETY: destroys only this private fixture HWND.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
fn handoff_stages_fresh_window_before_broadcast_and_suppresses_old_window_fallback() {
    run(
        "handoff_stages_fresh_window_before_broadcast_and_suppresses_old_window_fallback",
        || {
            let _apartment = native::Apartment::new().unwrap();
            let _dpi = native::PhysicalPixels::new().unwrap();
            let current_exe = std::env::current_exe().unwrap();

            let (mut host, peer, _, _) = broker_runtime(true, false);
            host.input_broker.take();
            drop(peer);
            host.state = SessionState::new(1).unwrap();
            let connection = host.state.connect("handoff-test".into()).unwrap();
            let (sender, mut events) = mpsc::channel(256);
            host.clients.get_mut(&connection).unwrap().events = sender.into();

            // 1. Pre-existing window of the target executable (`win_old`).
            let win_old_hwnd = DesktopRootWindow::new("prior-window");
            let win_old_target = host.tracker.track(win_old_hwnd.0).unwrap();
            let win_old = win_old_target.id().value();
            host.observed = 0;
            host.observe();
            assert!(
                host.catalog.members.contains_key(&win_old),
                "prior desktop window must be observed"
            );
            let old_desktop_app = host.catalog.members[&win_old].app_id;
            while events.try_recv().is_ok() {}

            // 2. Register an active pre-exit `LaunchHandoff` (exited_at = None)
            //    whose `prior_windows` includes `win_old`, then open `win_fresh`.
            let launched_app_1 = host.catalog.reserve_managed().unwrap();
            let prior_1: HashSet<u64> = HashSet::from([win_old]);
            host.insert_test_launch_handoff(launched_app_1, current_exe.clone(), prior_1, None);

            let win_fresh_hwnd = DesktopRootWindow::new("fresh-window");
            let win_fresh_target = host.tracker.track(win_fresh_hwnd.0).unwrap();
            let win_fresh = win_fresh_target.id().value();
            host.observed = 0;
            host.observe();

            // Fresh window must be adopted BEFORE `WindowOpened` is broadcast,
            // leaving `win_old` untouched and emitting no phantom desktop `AppClosed`.
            assert!(!host.launch_handoffs.contains_key(&launched_app_1));
            assert!(host.handoff_adopted_apps.contains_key(&launched_app_1));
            assert_eq!(host.catalog.members[&win_fresh].app_id, launched_app_1);
            assert_eq!(host.catalog.members[&win_old].app_id, old_desktop_app);

            let emitted: Vec<ServerEvent> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|out| match out {
                    Outbound::Control(ev) => Some(ev),
                    _ => None,
                })
                .collect();
            let opened_fresh: Vec<_> = emitted
                .iter()
                .filter_map(|ev| match ev {
                    ServerEvent::WindowOpened { window } if window.window_id == win_fresh => {
                        Some(window.app_id)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                opened_fresh,
                vec![launched_app_1],
                "initial WindowOpened must already carry the launched app_id"
            );
            assert!(
                !emitted
                    .iter()
                    .any(|ev| matches!(ev, ServerEvent::AppClosed { .. })),
                "staging a fresh handoff root must not emit a phantom desktop AppClosed"
            );

            // 3. Transaction boundary / rollback check: staging onto `Observation`
            //    without committing must leave `host.catalog` and `launch_handoffs` untouched.
            let launched_app_2 = host.catalog.reserve_managed().unwrap();
            let prior_2: HashSet<u64> = HashSet::from([win_old, win_fresh]);
            host.insert_test_launch_handoff(launched_app_2, current_exe.clone(), prior_2, None);
            let win_third_hwnd = DesktopRootWindow::new("rollback-window");
            let win_third_target = host.tracker.track(win_third_hwnd.0).unwrap();
            let win_third = win_third_target.id().value();

            let desktop = host.tracker.discover_visible().unwrap();
            let grant = native::desktop_windows::eligible_cached(
                &host.tracker,
                &desktop,
                &mut host.eligibility_cache,
                |id| host.catalog.is_desktop_member(id),
            )
            .unwrap();
            let mapped = HashSet::new();
            let mut observation = host
                .catalog
                .observe(desktop, Some(&grant), &mapped)
                .unwrap();
            let _staged_dropped = host
                .stage_launch_handoffs_in_observation(&mut observation, &mapped)
                .unwrap();
            assert_eq!(observation.members()[&win_third].app_id, launched_app_2);
            assert!(!observation.is_desktop_root(win_third));
            drop(observation);
            assert!(host.launch_handoffs.contains_key(&launched_app_2));
            assert!(!host.catalog.members.contains_key(&win_third));
            host.launch_handoffs.remove(&launched_app_2);
            host.catalog.retire_managed(launched_app_2);
            drop(win_third_hwnd);

            // 4. Fallback guards (`find_handoff_window`):
            //    Map `win_fresh` as a parked attachment while `win_old` stays unmapped.
            let identity = host
                .state
                .attach(
                    connection,
                    ViewTarget::Window {
                        app_id: launched_app_1,
                        window_id: win_fresh,
                    },
                )
                .unwrap();
            let members = host.catalog.family(win_fresh).unwrap();
            let stream = WindowStream::new(
                identity.clone(),
                &win_fresh_target,
                &members,
                host.worker.clone(),
                false,
            )
            .unwrap();
            let passive =
                parallel_views::Passive::new_for_test(identity, win_fresh_target.clone(), stream)
                    .unwrap();
            host.parallel.parked.insert(passive.identity.id, passive);

            let launched_app_3 = host.catalog.reserve_managed().unwrap();
            // 4a. Fresh window already mapped -> NEVER fall back to old unmapped `win_old`.
            let prior_only_old = HashSet::from([win_old]);
            assert_eq!(
                host.find_handoff_window_for_test(
                    launched_app_3,
                    &current_exe,
                    &prior_only_old,
                    true,
                ),
                (None, true)
            );

            // 4b. Already-mapped prior window is foreground -> NEVER hijack background `win_old`.
            let prior_both = HashSet::from([win_old, win_fresh]);
            host.catalog
                .members
                .get_mut(&win_fresh)
                .unwrap()
                .snapshot
                .foreground = true;
            assert_eq!(
                host.find_handoff_window_for_test(launched_app_3, &current_exe, &prior_both, true,),
                (None, false)
            );

            // 4c. No fresh window and no mapped foreground window -> single-window reuse
            //     still falls back to unmapped `win_old` after grace period.
            host.catalog
                .members
                .get_mut(&win_fresh)
                .unwrap()
                .snapshot
                .foreground = false;
            assert_eq!(
                host.find_handoff_window_for_test(launched_app_3, &current_exe, &prior_both, true,),
                (Some(win_old), false)
            );

            // 4d. Floating overlays and transient popups are never adopted as handoff roots.
            host.catalog
                .members
                .get_mut(&win_old)
                .unwrap()
                .floating_overlay = true;
            assert_eq!(
                host.find_handoff_window_for_test(launched_app_3, &current_exe, &prior_both, true,),
                (None, false)
            );
            let old_member = host.catalog.members.get_mut(&win_old).unwrap();
            old_member.floating_overlay = false;
            old_member.transient_popup = true;
            assert_eq!(
                host.find_handoff_window_for_test(launched_app_3, &current_exe, &prior_both, true,),
                (None, false)
            );

            host.parallel.parked.clear();
        },
    );
}

#[test]
fn request_keyframe_skips_snapshot_for_uncapturable_window_and_throttles_capturable() {
    run(
        "request_keyframe_skips_snapshot_for_uncapturable_window_and_throttles_capturable",
        || {
            let mut fixture = Fixture::new();
            let conn = fixture.connection;
            let root_id = fixture.targets[0].id().value();
            fixture.host.clients.get_mut(&conn).unwrap().telemetry = Some(std::sync::Arc::new(
                crate::network::HostNetTelemetry::dummy(),
            ));
            assert!(fixture.host.last_stall_dump.is_none());

            // 1. Uncapturable (hidden/minimized) parked window replies cleanly
            //    without recording a pipeline snapshot.
            {
                let member = fixture.host.catalog.members.get_mut(&root_id).unwrap();
                member.snapshot.visible = false;
            }
            fixture.host.message(Message::Control {
                connection: conn,
                request: ControlRequest {
                    id: RequestId::new(901).unwrap(),
                    command: Command::RequestKeyframe { attachment: 1 },
                },
            });
            assert!(
                fixture.host.last_stall_dump.is_none(),
                "uncapturable window must not spam host_pipeline_snapshot"
            );
            assert!(fixture.drain().iter().any(|ev| matches!(
                ev,
                ServerEvent::KeyframeRequested { request_id, attachment: 1 } if request_id.get() == 901
            )));

            // 2. Zero-rect client geometry is also uncapturable.
            {
                let member = fixture.host.catalog.members.get_mut(&root_id).unwrap();
                member.snapshot.visible = true;
                member.snapshot.minimized = false;
                member.snapshot.client = anyremote_windows_control::Rect {
                    left: 10,
                    top: 10,
                    right: 10,
                    bottom: 100,
                };
            }
            fixture.host.message(Message::Control {
                connection: conn,
                request: ControlRequest {
                    id: RequestId::new(902).unwrap(),
                    command: Command::RequestKeyframe { attachment: 1 },
                },
            });
            assert!(fixture.host.last_stall_dump.is_none());
            fixture.drain();

            // 3. Capturable window records one snapshot and respects the 5s cooldown
            //    on immediate follow-up requests (`force = false`).
            {
                let member = fixture.host.catalog.members.get_mut(&root_id).unwrap();
                member.snapshot.window = anyremote_windows_control::Rect {
                    left: 0,
                    top: 0,
                    right: 320,
                    bottom: 180,
                };
                member.snapshot.client = anyremote_windows_control::Rect {
                    left: 8,
                    top: 30,
                    right: 312,
                    bottom: 172,
                };
            }
            fixture.host.message(Message::Control {
                connection: conn,
                request: ControlRequest {
                    id: RequestId::new(903).unwrap(),
                    command: Command::RequestKeyframe { attachment: 1 },
                },
            });
            let first_dump = fixture
                .host
                .last_stall_dump
                .expect("capturable keyframe_req should record initial snapshot");
            fixture.host.message(Message::Control {
                connection: conn,
                request: ControlRequest {
                    id: RequestId::new(904).unwrap(),
                    command: Command::RequestKeyframe { attachment: 1 },
                },
            });
            assert_eq!(
                fixture.host.last_stall_dump,
                Some(first_dump),
                "back-to-back keyframe_req must respect snapshot cooldown"
            );
            fixture.drain();
        },
    );
}
