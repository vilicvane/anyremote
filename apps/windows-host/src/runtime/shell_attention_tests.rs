use super::*;
use anyremote_session::{Geometry, RequestId};

fn window(id: u64) -> WindowInfo {
    WindowInfo {
        window_id: id,
        app_id: 1,
        role: WindowRole::Independent,
        frame: None,
        mode: None,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
        parent_window_id: None,
        title: "own fixture".into(),
        app_name: None,
        app_group_id: None,
        process_id: 1,
        process_start_time: None,
        dpi: 96,
        monitor_dpi: 96,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 1, 1],
            client: [0, 0, 1, 1],
            capture_origin: [0, 0],
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground: false,
    }
}
fn directory(model: &mut Model, connection: u64, ids: &[u64]) {
    model.delivered(
        connection,
        &ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: ids.iter().copied().map(window).collect(),
        },
    );
}
fn model() -> Model {
    let mut m = Model::default();
    m.replace(1, 1, vec![registered(10, 1, 1, 1, 0)]).unwrap();
    directory(&mut m, 7, &[1]);
    m
}

fn registered(
    hwnd: usize,
    window_id: u64,
    app: u64,
    revision: u64,
    owner: usize,
) -> RegisteredRoot {
    RegisteredRoot {
        scope: RootScope {
            hwnd,
            window_id,
            app,
            owner,
        },
        revision,
    }
}

// These existing model cases supply a successful unchanged source snapshot.
// Deferred/failed reads are exercised separately without consuming pending work.
fn complete_pending(model: &mut Model) -> Vec<Hint> {
    model
        .pending()
        .into_iter()
        .flat_map(|hint| model.complete(&hint, hint.revision))
        .collect()
}

#[path = "shell_redraw_tests.rs"]
mod lost_redraw;

// Native field observations can arrive during initial authorization or after
// a hook marker. Wait for the actor to publish the current catalog revision.
fn settle(runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let observation = runtime.require_observed();
        assert!(runtime.catalog_fault.is_none());
        if observation.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "catalog observation did not settle: {observation:?}"
        );
        std::thread::yield_now();
    }
}

#[test]
fn exact_flash_authorized_roots_only_and_bounded_coalescing() {
    let mut m = model();
    for event in [0, 1, 5, 13, 0x8004] {
        m.receive(event, 10);
    }
    m.receive(FLASH, 11);
    assert!(complete_pending(&mut m).is_empty());
    for _ in 0..100 {
        m.receive(FLASH, 10);
    }
    let hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 1);
    assert_eq!((hints[0].connection, hints[0].window_id), (7, 1));
    assert!(complete_pending(&mut m).is_empty());
}
#[test]
fn new_connections_and_new_directory_entries_cannot_replay_an_earlier_hint() {
    let mut m = model();
    m.receive(FLASH, 10);
    directory(&mut m, 8, &[1]);
    directory(&mut m, 9, &[]);
    let hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].connection, 7);
    m.receive(FLASH, 10);
    assert_eq!(complete_pending(&mut m).len(), 2);
    m.known.remove(&7);
    m.receive(FLASH, 10);
    directory(&mut m, 7, &[1]);
    let hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 1);
    assert_eq!(hints[0].connection, 8);
}
#[test]
fn changed_identity_revision_desktop_or_retired_directory_discards_old_hint() {
    for (epoch, roots) in [
        (1, vec![registered(10, 2, 1, 1, 0)]),
        (1, vec![registered(10, 1, 1, 2, 0)]),
        (2, vec![registered(10, 1, 1, 1, 0)]),
        (1, vec![]),
    ] {
        let mut m = model();
        m.receive(FLASH, 10);
        m.replace(epoch, 2, roots).unwrap();
        assert!(complete_pending(&mut m).is_empty());
    }
    let mut m = model();
    m.receive(FLASH, 10);
    m.delivered(7, &ServerEvent::WindowClosed { window_id: 1 });
    assert!(complete_pending(&mut m).is_empty());
    let mut m = model();
    m.receive(FLASH, 10);
    assert!(
        m.replace(
            1,
            1,
            vec![registered(10, 1, 1, 1, 0), registered(10, 2, 1, 1, 0)]
        )
        .is_err()
    );
    assert!(complete_pending(&mut m).is_empty());
}

#[test]
fn unchanged_root_reconciliation_keeps_hint_without_replaying_it_to_new_directory() {
    let mut m = model();
    m.receive(FLASH, 10);
    // A directory refresh caused by an unrelated window keeps the same strong
    // source identity/revision and desktop epoch. No global revision is a source.
    m.replace(1, 1, vec![registered(10, 1, 1, 1, 0)]).unwrap();
    directory(&mut m, 7, &[1]);
    directory(&mut m, 8, &[1]);
    let hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 1);
    assert_eq!((hints[0].connection, hints[0].window_id), (7, 1));
    assert!(complete_pending(&mut m).is_empty());
}
#[test]
fn hidden_observer_dispatch_filters_other_shell_messages_and_unregisters() {
    let mut observer = Observer::new().unwrap();
    observer.shared.borrow_mut().model = model();
    let message = observer.shared.borrow().message;
    // SAFETY: synchronous messages to this test's own hidden observer, not Shell
    // publication, real flashing, foreign APP dispatch or input. LPARAM is scalar.
    unsafe {
        let _ = SendMessageW(observer.hwnd, message, Some(WPARAM(5)), Some(LPARAM(10)));
        let _ = SendMessageW(
            observer.hwnd,
            message,
            Some(WPARAM(FLASH)),
            Some(LPARAM(11)),
        );
    }
    assert!(complete_pending(&mut observer.shared.borrow_mut().model).is_empty());
    // SAFETY: same owned hidden window, testing the registered WndProc only.
    unsafe {
        let _ = SendMessageW(
            observer.hwnd,
            message,
            Some(WPARAM(FLASH)),
            Some(LPARAM(10)),
        );
        let _ = SendMessageW(
            observer.hwnd,
            message,
            Some(WPARAM(REDRAW)),
            Some(LPARAM(10)),
        );
    }
    let hints = complete_pending(&mut observer.shared.borrow_mut().model);
    assert_eq!(hints.len(), 2);
    assert_ne!(hints[0].kind, hints[1].kind);
    observer.clear();
    drop(observer);
    assert!(Observer::new().is_ok());
}

#[test]
#[ignore = "real Shell FlashWindowEx: dedicated AnyRemote VM only; never run on user desktop"]
fn native_own_window_flash_reaches_registered_shell_observer() {
    use windows::{
        Win32::System::SystemInformation::{ComputerNamePhysicalNetBIOS, GetComputerNameExW},
        core::PWSTR,
    };
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: bounded native machine-name query; no environment-name spoofing.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalNetBIOS,
            Some(PWSTR(name.as_mut_ptr())),
            &mut len,
        )
        .unwrap();
    }
    let name = String::from_utf16(&name[..len as usize]).unwrap();
    assert!(
        [
            "ANYREMOTE-LAB",
            "ANYREMOTE-A9457",
            "ANYREMOTE-VIEW2",
            "ANYREMOTE-UI2"
        ]
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected)),
        "native attention test requires the dedicated VM"
    );
    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: stop flashing and close only this test's own window, same UI thread.
            unsafe {
                let _ = FlashWindowEx(&FLASHWINFO {
                    cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                    hwnd: self.0,
                    dwFlags: FLASHW_STOP,
                    ..Default::default()
                });
                let _ = DestroyWindow(self.0);
            }
        }
    }
    // SAFETY: a fixture window in the already-gated dedicated VM, no activation.
    let source = Window(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("AnyRemote own Shell attention fixture"),
            WS_OVERLAPPEDWINDOW,
            30,
            30,
            240,
            160,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    // SAFETY: only the explicit VM fixture is made visible without activation.
    unsafe {
        let _ = ShowWindow(source.0, SW_SHOWNOACTIVATE);
    }
    let tracker = WindowTracker::new().unwrap();
    let target = tracker.track(source.0).unwrap();
    let observer = Observer::new().unwrap();
    {
        let mut shared = observer.shared.borrow_mut();
        shared
            .model
            .replace(
                1,
                1,
                vec![registered(
                    source.0.0 as usize,
                    target.id().value(),
                    1,
                    1,
                    0,
                )],
            )
            .unwrap();
        directory(&mut shared.model, 7, &[target.id().value()]);
    }
    // SAFETY: this single native Flash is limited to the explicit own VM HWND.
    // BOOL is the previous active state, not a success acknowledgement.
    unsafe {
        let _ = FlashWindowEx(&FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd: source.0,
            dwFlags: FLASHW_TRAY,
            uCount: 1,
            dwTimeout: 0,
        });
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        // SAFETY: dispatch only the fixture/observer thread's queue; no input generation.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        let hints: Vec<_> = complete_pending(&mut observer.shared.borrow_mut().model)
            .into_iter()
            .filter(|hint| hint.kind == HintKind::Attention)
            .collect();
        if !hints.is_empty() {
            assert_eq!(hints.len(), 1);
            assert_eq!(hints[0].window_id, target.id().value());
            target.validate().unwrap();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "real Shell attention event not observed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn icon_and_attention_coalesce_independently_across_a_directory_refresh() {
    let mut m = model();
    m.receive(REDRAW, 10);
    m.receive(FLASH, 10);
    m.receive(REDRAW, 10);
    directory(&mut m, 8, &[1]); // no replay to a new client
    let mut hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 2);
    assert!(hints.iter().all(|h| h.connection == 7 && h.window_id == 1));
    assert_ne!(hints.pop().unwrap().kind, hints.pop().unwrap().kind);
    m.receive(FLASH, 10);
    m.receive(REDRAW, 10);
    m.replace(1, 2, vec![registered(10, 1, 1, 5, 0)]).unwrap();
    assert!(m.pending().iter().all(|hint| hint.revision == 5));
    let hints = complete_pending(&mut m);
    assert_eq!(hints.len(), 2);
    assert!(hints.iter().all(|h| h.kind == HintKind::Icon));
    m.receive(REDRAW, 10);
    m.replace(1, 2, vec![registered(10, 2, 1, 1, 0)]).unwrap(); // reused numeric HWND
    assert!(complete_pending(&mut m).is_empty());
}

#[test]
fn redraw_bursts_fan_out_only_to_each_roots_existing_directory_grants() {
    let mut m = Model::default();
    m.replace(
        1,
        1,
        vec![registered(10, 1, 1, 1, 0), registered(20, 2, 1, 1, 0)],
    )
    .unwrap();
    directory(&mut m, 7, &[1, 2]);
    directory(&mut m, 8, &[1]);
    directory(&mut m, 9, &[]);
    for _ in 0..10_000 {
        m.receive(REDRAW, 10);
        m.receive(REDRAW, 20);
        m.receive(REDRAW, 30); // no native root grant
    }
    directory(&mut m, 10, &[1, 2]); // new directory, no replay
    let mut actual: Vec<_> = complete_pending(&mut m)
        .into_iter()
        .map(|h| {
            assert_eq!(h.kind, HintKind::Icon);
            (h.connection, h.window_id)
        })
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, [(7, 1), (7, 2), (8, 1)]);
    assert!(complete_pending(&mut m).is_empty());
}

#[test]
fn redraw_is_discarded_on_epoch_identity_or_directory_retirement() {
    for (epoch, roots) in [
        (2, vec![registered(10, 1, 1, 1, 0)]),
        (1, vec![registered(10, 2, 1, 1, 0)]),
        (1, vec![]),
    ] {
        let mut m = model();
        m.receive(REDRAW, 10);
        m.replace(epoch, 2, roots).unwrap();
        assert!(complete_pending(&mut m).is_empty());
    }
    let mut owned = window(1);
    owned.role = WindowRole::Owned;
    owned.parent_window_id = Some(2);
    for event in [
        ServerEvent::WindowClosed { window_id: 1 },
        ServerEvent::WindowChanged {
            root_translation: None,
            window: owned,
        },
        ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: Vec::new(),
        },
    ] {
        let mut m = model();
        m.receive(REDRAW, 10);
        m.delivered(7, &event);
        assert!(complete_pending(&mut m).is_empty());
    }
    let mut m = model();
    m.receive(REDRAW, 10);
    m.known.remove(&7); // disconnect before drain
    assert!(complete_pending(&mut m).is_empty());
}

/// Actual actor/native-identity/control-queue path on a private non-input desktop.
/// The test never switches desktops or exposes its windows to the user's desktop.
/// The Shell message is injected only into our observer: this is not evidence
/// that Explorer publishes REDRAW after WM_SETICON or of remote icon pixels.
mod actor {
    use super::*;
    use crate::runtime::cleanup::tests::{broker_runtime, native_test_desktop};

    pub(super) struct Window(Option<HWND>);
    impl Window {
        pub(super) fn new() -> Self {
            // SAFETY: initially hidden, minimized, non-activating own window on
            // the private non-input desktop. No native input is used.
            Self(Some(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("Shell redraw fixture"),
                    WS_OVERLAPPEDWINDOW | WS_MINIMIZE,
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
            }))
        }
        pub(super) fn hwnd(&self) -> HWND {
            self.0.unwrap()
        }
        pub(super) fn close(&mut self) {
            if let Some(hwnd) = self.0.take() {
                // SAFETY: destroys only this thread's own hidden fixture.
                unsafe { DestroyWindow(hwnd).unwrap() };
            }
        }
    }
    impl Drop for Window {
        fn drop(&mut self) {
            self.close();
        }
    }
    pub(super) fn runtime(
        windows: [HWND; 2],
    ) -> (Runtime, mpsc::Receiver<Outbound>, [TrackedWindow; 2]) {
        let observer = Observer::new().unwrap();
        let (mut runtime, peer, mut received, _) = broker_runtime(false, false);
        runtime.input_broker.take();
        drop(peer);
        runtime.state = SessionState::new(1).unwrap();
        assert_eq!(runtime.state.connect("existing fixture".into()).unwrap(), 1);
        runtime.attention = Some(observer);
        let targets = windows.map(|hwnd| runtime.tracker.track(hwnd).unwrap());
        for target in &targets {
            runtime.catalog.authorize(target.clone(), false).unwrap();
        }
        runtime.observed = 0;
        settle(&mut runtime);
        assert!(
            targets
                .iter()
                .all(|t| runtime.announced.contains_key(&t.id().value()))
        );
        drain(&mut received);
        (runtime, received, targets)
    }
    pub(super) fn drain(receiver: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
        std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|event| match event {
                Outbound::Control(event) => event,
                Outbound::Input(_) => panic!("Shell notifications must not create input events"),
            })
            .collect()
    }
    pub(super) fn connect(runtime: &mut Runtime) -> (u64, mpsc::Receiver<Outbound>) {
        static NEXT_PEER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let peer_num = NEXT_PEER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (events, mut received) = mpsc::channel(16);
        let (result, mut connection) = oneshot::channel();
        runtime.message(Message::Connect {
            peer: format!("own Shell actor fixture-{peer_num}"),
            events: events.into(),
            media: mpsc::channel(1).0,
            persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            audio: mpsc::channel(4).0,
            audio_datagram: None,
            microphone: tokio::sync::watch::channel(None).0,
            cancellation: Cancellation::new().unwrap(),
            telemetry: None,
            result,
        });
        drain(&mut received);
        (connection.try_recv().unwrap().0, received)
    }
    pub(super) fn list(
        runtime: &mut Runtime,
        connection: u64,
        received: &mut mpsc::Receiver<Outbound>,
    ) {
        runtime.message(Message::Control {
            connection,
            request: ControlRequest {
                id: RequestId::new(1).unwrap(),
                command: Command::ListWindows,
            },
        });
        let events = drain(received);
        assert!(
            matches!(events.as_slice(), [ServerEvent::Windows { windows, .. }] if windows.len() == 2),
            "{events:?}"
        );
    }
    fn redraw(runtime: &Runtime, source: &Window) {
        let observer = runtime.attention.as_ref().unwrap();
        let message = observer.shared.borrow().message;
        // SAFETY: synchronous pointer-free dispatch to our own hidden observer.
        unsafe {
            SendMessageW(
                observer.hwnd,
                message,
                Some(WPARAM(REDRAW)),
                Some(LPARAM(source.hwnd().0 as isize)),
            )
        };
    }
    fn icons(received: &mut mpsc::Receiver<Outbound>) -> Vec<u64> {
        let mut ids: Vec<_> = drain(received)
            .into_iter()
            .map(|event| match event {
                ServerEvent::WindowAssetChanged {
                    window_id,
                    kind: anyremote_session::WindowAssetKind::Icon,
                } => window_id,
                other => panic!("unexpected Shell side effect: {other:?}"),
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn redraw_reaches_multiple_roots_and_connections_without_attachment_or_input() {
        if native_test_desktop::isolated(
            "runtime::shell_attention::tests::actor::redraw_reaches_multiple_roots_and_connections_without_attachment_or_input",
        ) {
            return;
        }
        native_test_desktop::run(redraw_actor);
    }

    fn redraw_actor() {
        let _apartment = native::Apartment::new().unwrap();
        let _dpi = native::PhysicalPixels::new().unwrap();
        let first = Window::new();
        let second = Window::new();
        let marker = Window::new();
        // Create all native UI before the tracker so setup CREATE events cannot
        // be mistaken for a later marker or cross a root snapshot.
        let (mut runtime, mut received, targets) = runtime([first.hwnd(), second.hwnd()]);
        let marker_target = runtime.tracker.track(marker.hwnd()).unwrap();
        let mut ids: Vec<_> = targets.iter().map(|target| target.id().value()).collect();
        let (connection2, mut received2) = connect(&mut runtime);
        let (_, mut unlisted) = connect(&mut runtime);
        list(&mut runtime, 1, &mut received);
        list(&mut runtime, connection2, &mut received2);
        let state = runtime.state.snapshot();
        // SAFETY: read-only snapshot of this private desktop's foreground.
        let foreground = unsafe { GetForegroundWindow() };
        for _ in 0..100 {
            redraw(&runtime, &first);
            redraw(&runtime, &second);
        }
        runtime.announce_attention();
        ids.sort_unstable();
        assert_eq!(icons(&mut received), ids);
        assert_eq!(icons(&mut received2), ids);
        assert!(drain(&mut unlisted).is_empty());
        runtime.announce_attention();
        assert!(drain(&mut received).is_empty());

        let target = runtime.tracker.track(first.hwnd()).unwrap();
        let previous_revision = target.snapshot().unwrap().input_revision;
        redraw(&runtime, &first);
        // SAFETY: changes only the enabled state of our private fixture. This
        // is read by the real snapshot and invalidates input, not root identity.
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(first.hwnd(), false);
        }
        native_test_desktop::state_change_marker(&runtime.tracker, &marker_target);
        let current = target.snapshot().unwrap();
        assert!(!current.enabled);
        assert!(current.input_revision > previous_revision);
        runtime.announce_attention();
        assert_eq!(icons(&mut received), [target.id().value()]);
        assert_eq!(icons(&mut received2), [target.id().value()]);
        assert!(drain(&mut unlisted).is_empty());

        // Native state has changed before catalog reconciliation: an old
        // minimized snapshot must not admit a now-hidden ordinary root.
        redraw(&runtime, &first);
        // SAFETY: restores then hides only our own non-activating fixture on
        // the private non-input desktop, which is never switched to the user.
        // Merely clearing WS_MINIMIZE does not restore Windows' show state.
        unsafe {
            let _ = ShowWindow(first.hwnd(), SW_SHOWNOACTIVATE);
            let _ = ShowWindow(first.hwnd(), SW_HIDE);
            assert!(!IsWindowVisible(first.hwnd()).as_bool());
            assert!(!IsIconic(first.hwnd()).as_bool());
        }
        runtime.announce_attention();
        assert!(drain(&mut received).is_empty());
        assert!(drain(&mut received2).is_empty());

        redraw(&runtime, &second);
        runtime.desktop_ready_revision = None;
        runtime.announce_attention();
        assert!(drain(&mut received).is_empty());
        assert!(drain(&mut received2).is_empty());
        runtime.desktop_ready_revision = Some(runtime.input_desktop.current().revision);
        runtime.refresh_attention();
        runtime.announce_attention(); // discarded while not Ready, never replayed
        assert!(drain(&mut received).is_empty());

        redraw(&runtime, &second);
        // SAFETY: changes only our own private fixture's native owner. Both
        // HWNDs stay on this test thread; no user window is acquired or changed.
        unsafe { SetWindowLongPtrW(second.hwnd(), GWLP_HWNDPARENT, first.hwnd().0 as isize) };
        assert_eq!(
            runtime
                .tracker
                .track(second.hwnd())
                .unwrap()
                .snapshot()
                .unwrap()
                .owner,
            Some(first.hwnd())
        );
        runtime.announce_attention();
        assert!(drain(&mut received).is_empty());
        assert!(drain(&mut received2).is_empty());
        assert_eq!(runtime.state.snapshot(), state);
        assert!(runtime.active.is_none());
        assert!(runtime.parallel.parked.is_empty());
        // SAFETY: confirms the own fixture did not activate a window.
        assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        assert!(runtime.failed_clients.is_empty());
    }
}
