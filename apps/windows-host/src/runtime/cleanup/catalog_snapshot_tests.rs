//! Real catalog/actor queues on a private non-input desktop. The desktop-state
//! observer is synthetic; HWND lifetimes, strong identities and incomplete
//! discovery are real. This does not exercise input injection or desktop switching.
use super::*;
use anyremote_session::{InputDesktopState, WindowInfo};
use windows::core::w;

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: hidden STATIC owned by this private desktop's UI thread;
        // no activation, physical input or user desktop access.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("AnyRemote catalog snapshot fixture"),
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
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: only the same-thread fixture HWND is destroyed.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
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

fn settle(runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pump();
        runtime.observe();
        if runtime.observation_recovery.is_none()
            && runtime.catalog_fault.is_none()
            && runtime.observed == runtime.tracker.revision()
            && runtime.observed_desktop_revision == runtime.desktop_catalog_revision()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "catalog did not settle: fault={:?}, recovery={}, observed={}, tracker={}, epoch={:?}/{:?}",
            runtime.catalog_fault,
            runtime.observation_recovery.is_some(),
            runtime.observed,
            runtime.tracker.revision(),
            runtime.observed_desktop_revision,
            runtime.desktop_catalog_revision(),
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn drain(events: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| match event {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}

fn connect(runtime: &mut Runtime) -> (u64, mpsc::Receiver<Outbound>) {
    static NEXT_PEER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let peer_num = NEXT_PEER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (events, received) = mpsc::channel(64);
    let (result, mut response) = oneshot::channel();
    runtime.message(Message::Connect {
        peer: format!("catalog snapshot fixture-{peer_num}"),
        events: events.into(),
        media: mpsc::channel(1).0,
        persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        audio: mpsc::channel(1).0,
        audio_datagram: None,
        microphone: tokio::sync::watch::channel(None).0,
        cancellation: Cancellation::new().unwrap(),
        telemetry: None,
        result,
    });
    (response.try_recv().unwrap().0, received)
}

fn list(
    runtime: &mut Runtime,
    connection: u64,
    events: &mut mpsc::Receiver<Outbound>,
    id: u64,
) -> Vec<WindowInfo> {
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command: Command::ListWindows,
        },
    });
    let replies = drain(events);
    let [
        ServerEvent::Windows {
            request_id,
            windows,
        },
    ] = replies.as_slice()
    else {
        panic!("expected one correlated complete directory: {replies:?}");
    };
    assert_eq!(request_id.get(), id);
    windows.clone()
}

#[test]
fn joining_clients_get_same_epoch_snapshot_then_replay_after_incomplete_new_epoch() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::joining_clients_get_same_epoch_snapshot_then_replay_after_incomplete_new_epoch"
    )) {
        return;
    }
    native_test_desktop::run(|| {
        let stable = Window::new();
        let (mut runtime, peer, mut original_events, _) = broker_runtime(false, false);
        runtime.input_broker.take();
        drop(peer);
        runtime.state = SessionState::new(1).unwrap();
        let original = runtime
            .state
            .connect("original directory subscriber".into())
            .unwrap();
        assert!(runtime.clients.contains_key(&original));
        runtime.desktop_authorized = true;
        let target = runtime.tracker.track(stable.0).unwrap();
        let id = target.id().value();
        pump();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        runtime.observed = 0;
        settle(&mut runtime);
        let published = runtime.announced[&id].clone();
        assert!(!runtime.catalog.is_desktop_member(id)); // Explicit grant takes precedence.
        let published_epoch = runtime.desktop_catalog_revision().unwrap();
        assert_eq!(runtime.observed_desktop_revision, Some(published_epoch));
        assert_eq!(
            drain(&mut original_events),
            [ServerEvent::WindowOpened {
                window: published.clone()
            }],
        );

        let incomplete = Window::new();
        let second_tracker = WindowTracker::new().unwrap();
        let missing = second_tracker.track(incomplete.0).unwrap();
        let discovered = runtime.tracker.track(incomplete.0).unwrap();
        assert_ne!(missing.id(), discovered.id());
        assert_eq!(missing.hwnd(), discovered.hwnd());
        pump();
        runtime.catalog.authorize(missing.clone(), false).unwrap();
        // Explicit grants normally precede initial observation. This incremental
        // fixture invalidates the sealed observation, not the native identity.
        runtime.observed = 0;
        runtime.observe();
        assert!(missing.validate().is_ok());
        assert!(runtime.observation_recovery.is_some());
        assert!(runtime.catalog_fault.is_none());
        assert_eq!(runtime.announced[&id], published);
        assert!(!runtime.announced.contains_key(&missing.id().value()));

        let (same_epoch, mut same_events) = connect(&mut runtime);
        drain(&mut same_events);
        assert_eq!(
            list(&mut runtime, same_epoch, &mut same_events, 10),
            std::slice::from_ref(&published)
        );

        // Only the observer is synthetic. Production epoch fences and Ready
        // admission run unchanged, with no active input owner to retire.
        runtime
            .input_desktop
            .test_set_state(InputDesktopState::Unknown);
        runtime.observe_input_desktop(false).unwrap();
        assert!(!runtime.ordinary_desktop_ready());
        runtime
            .input_desktop
            .test_set_state(InputDesktopState::DefaultActive);
        runtime.observe_input_desktop(false).unwrap();
        runtime.confirm_input_desktop();
        let restored_epoch = runtime.desktop_catalog_revision().unwrap();
        assert_ne!(restored_epoch, published_epoch);
        assert_eq!(runtime.observed_desktop_revision, Some(published_epoch));
        assert!(runtime.observation_recovery.is_some());
        assert!(missing.validate().is_ok());
        let (new_epoch, mut new_events) = connect(&mut runtime);
        drain(&mut new_events);
        assert!(list(&mut runtime, new_epoch, &mut new_events, 11).is_empty());
        drain(&mut original_events);
        drain(&mut same_events);

        // Destroy only the extra fixture. A's identity, dimensions and metadata
        // remain unchanged: recovery itself must replay it to the waiting client.
        drop(incomplete);
        assert!(missing.validate().is_err());
        settle(&mut runtime);
        assert_eq!(runtime.observed_desktop_revision, Some(restored_epoch));
        assert_eq!(runtime.announced[&id], published);
        assert!(target.validate().is_ok());
        for events in [&mut original_events, &mut same_events, &mut new_events] {
            let events = drain(events);
            let opens: Vec<_> = events
                .iter()
                .filter(|event| matches!(event, ServerEvent::WindowOpened { .. }))
                .collect();
            assert_eq!(
                opens,
                [&ServerEvent::WindowOpened {
                    window: published.clone()
                }],
                "{events:?}"
            );
            assert!(!events.iter().any(|event| matches!(
                event,
                ServerEvent::Error { .. }
                    | ServerEvent::Fault { .. }
                    | ServerEvent::WindowChanged { .. }
            )));
        }
        runtime.observe();
        assert!(drain(&mut new_events).is_empty());
        assert_eq!(
            list(&mut runtime, new_epoch, &mut new_events, 12),
            [published]
        );
        assert!(runtime.failed_clients.is_empty());
        assert!(
            runtime
                .clients
                .values()
                .all(|client| !client.cancellation.is_cancelled())
        );
        assert!(runtime.state.snapshot().attachments.is_empty());
        assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    });
}
