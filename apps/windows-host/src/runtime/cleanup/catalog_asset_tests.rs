//! Actor lifecycle tests use real, never-shown HWND lifetimes and the actual
//! worker/channel/event path. Only native asset acquisition is controlled; the
//! minimized-root admission and identity checks are real. Each child attaches
//! its fixture thread to a fresh non-input desktop before creating any UI; it
//! never switches the user's input desktop. Unrelated tests' global WinEvents
//! therefore cannot prevent this catalog from converging. These are not WGC
//! pixel or native input acceptance tests.
use super::native_test_desktop::TestDesktop;
use super::*;
use anyremote_session::{WindowAsset, WindowAssetKind, WindowBitmap};
use std::sync::{Arc, mpsc as channel};
use windows::{
    Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject},
    core::w,
};

const BUDGET: Duration = Duration::from_secs(5);

fn isolated(name: &str) -> bool {
    super::native_test_desktop::isolated(&format!(
        "runtime::cleanup::tests::catalog_asset_tests::{name}"
    ))
}

struct Window(HWND);
impl Window {
    fn new(minimized: bool) -> Self {
        // SAFETY: this thread owns a hidden standard STATIC window. No show,
        // activation, input injection or global window lookup is performed.
        let window = Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("AnyRemote private catalog actor fixture"),
                WS_OVERLAPPEDWINDOW
                    | if minimized {
                        WS_MINIMIZE
                    } else {
                        WINDOW_STYLE(0)
                    },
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
        // SAFETY: read-only checks of the HWND created immediately above.
        unsafe {
            assert!(!IsWindowVisible(window.0).as_bool());
            assert_eq!(IsIconic(window.0).as_bool(), minimized);
        }
        window
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: same creating thread destroys only its own hidden fixture.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

struct Started {
    window: u64,
    kind: WindowAssetKind,
    cancel: crate::window_thumbnail::Cancellation,
    finish: channel::SyncSender<Result<WindowAsset>>,
}
fn gates(runtime: &mut Runtime) -> channel::Receiver<Started> {
    let (started, received) = channel::sync_channel(8);
    runtime
        .assets
        .test_reader(Arc::new(move |target, kind, cancel| {
            target.validate()?;
            let (finish, result) = channel::sync_channel(1);
            started.send(Started {
                window: target.id().value(),
                kind,
                cancel: cancel.clone(),
                finish,
            })?;
            result.recv_timeout(BUDGET)?
        }));
    received
}
fn started(received: &channel::Receiver<Started>) -> Started {
    received.recv_timeout(BUDGET).unwrap()
}
fn value(kind: WindowAssetKind, byte: u8) -> WindowAsset {
    let image = WindowBitmap {
        width: 1,
        height: 1,
        rgba: vec![byte, 0, 0, 255],
    };
    match kind {
        WindowAssetKind::Icon => WindowAsset::Icon(image),
        WindowAssetKind::Thumbnail => WindowAsset::Thumbnail(image),
        WindowAssetKind::TaskbarProgress => WindowAsset::Unavailable(kind),
    }
}
fn finish(started: Started, byte: u8) {
    started.finish.send(Ok(value(started.kind, byte))).unwrap();
}
fn drain(receiver: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| receiver.try_recv().ok())
        .map(|message| match message {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}
fn pump() {
    // SAFETY: dispatch only this test thread's own fixture/tracker messages.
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
    let deadline = Instant::now() + BUDGET;
    loop {
        pump();
        runtime.observe();
        if runtime.observation_recovery.is_none()
            && runtime.catalog_fault.is_none()
            && runtime.observed == runtime.tracker.revision()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "catalog did not settle: fault={:?}, recovery={}, observed={}, tracker={}, roots={}",
            runtime.catalog_fault,
            runtime.observation_recovery.is_some(),
            runtime.observed,
            runtime.tracker.revision(),
            runtime.catalog.members.len()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn authorize(runtime: &mut Runtime, window: &Window) -> u64 {
    let target = runtime.tracker.track(window.0).unwrap();
    let id = target.id().value();
    assert!(!target.snapshot().unwrap().visible);
    runtime.catalog.authorize(target, false).unwrap();
    settle(runtime);
    id
}
fn request(runtime: &mut Runtime, connection: u64, id: u64, window: u64, kind: WindowAssetKind) {
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command: Command::ReadWindowAsset {
                window_id: window,
                kind,
            },
        },
    });
}
fn complete(runtime: &mut Runtime, remaining: usize) {
    let deadline = Instant::now() + BUDGET;
    loop {
        let remaining_time = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining_time.is_zero(), "asset worker did not complete");
        // SAFETY: the Runtime retains its real worker-completion event.
        let waited = unsafe {
            WaitForSingleObject(
                runtime.assets.event(),
                remaining_time.as_millis().max(1) as u32,
            )
        };
        assert_eq!(
            waited, WAIT_OBJECT_0,
            "missing actual worker completion wake"
        );
        runtime.complete_assets();
        if runtime.assets.test_pending_len() == remaining {
            return;
        }
    }
}
fn rejected(events: &[ServerEvent], id: u64) {
    assert!(
        events.iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, attachment: None, .. } if request_id.get() == id)),
        "missing correlated rejection {id}: {events:?}"
    );
    assert!(!events.iter().any(|event| matches!(event,
        ServerEvent::WindowAsset { request_id, .. } if request_id.get() == id)));
}
fn idle() -> (Runtime, mpsc::Receiver<Outbound>, u64) {
    let (mut runtime, peer, received, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime
        .state
        .connect("catalog asset oracle".into())
        .unwrap();
    assert!(runtime.clients.contains_key(&connection));
    (runtime, received, connection)
}

#[test]
fn applied_source_frame_style_emits_window_changed_without_resize_or_relisting() {
    if isolated("applied_source_frame_style_emits_window_changed_without_resize_or_relisting") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut events, _) = idle();
    // SAFETY: only visible on our private, never-activated desktop. Our
    // thread owns this top-level window and uses its normal nonclient layout.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("Window frame observation"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            30,
            30,
            500,
            330,
            None,
            None,
            None,
            None,
        )
        .unwrap()
    });
    let target = runtime.tracker.track(window.0).unwrap();
    let id = target.id().value();
    runtime.catalog.authorize(target, false).unwrap();
    settle(&mut runtime);
    let original = runtime.announced[&id].clone();
    assert!(original.frame.unwrap().can_maximize);
    drain(&mut events);
    // SAFETY: read the normal style of our live fixture.
    let style = unsafe { GetWindowLongW(window.0, GWL_STYLE) } as u32;
    for (bits, expected) in [(style & !WS_MAXIMIZEBOX.0, false), (style, true)] {
        // SAFETY: update only our own fixture on its creating thread. Apply
        // the frame without moving, resizing or activating the window.
        unsafe {
            assert_ne!(SetWindowLongW(window.0, GWL_STYLE, bits as i32), 0);
            SetWindowPos(
                window.0,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
        }
        let deadline = Instant::now() + BUDGET;
        loop {
            let revision = runtime.tracker.revision();
            settle(&mut runtime);
            if let Some(changed) = drain(&mut events)
                .into_iter()
                .find_map(|event| match event {
                    ServerEvent::WindowChanged { window }
                        if window.window_id == id
                            && window.frame.is_some_and(|f| f.can_maximize == expected) =>
                    {
                        Some(window)
                    }
                    _ => None,
                })
            {
                assert_eq!(changed.geometry.window, original.geometry.window);
                assert_eq!(changed.geometry.client, original.geometry.client);
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "missing native frame change: maximize={expected}"
            );
            runtime
                .tracker
                .wait_for_change(revision, Some(remaining))
                .unwrap();
        }
    }
}

#[test]
fn admission_requires_authorized_independent_root() {
    if isolated("admission_requires_authorized_independent_root") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(false);
    let owned = Window::new(true);
    let (mut runtime, mut events, connection) = idle();
    let gate = gates(&mut runtime);
    let id = authorize(&mut runtime, &window);
    let owned_id = authorize(&mut runtime, &owned);
    drain(&mut events);
    request(&mut runtime, connection, 1, id, WindowAssetKind::Icon);
    request(
        &mut runtime,
        connection,
        2,
        id + 100_000,
        WindowAssetKind::Icon,
    );
    runtime.catalog.members.get_mut(&owned_id).unwrap().role = WindowRole::Owned;
    request(&mut runtime, connection, 3, owned_id, WindowAssetKind::Icon);
    let replies = drain(&mut events);
    for request_id in 1..=3 {
        rejected(&replies, request_id);
    }
    assert_eq!(runtime.assets.test_pending_len(), 0);
    assert!(gate.try_recv().is_err());
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(runtime.active.is_none());
    assert!(
        !runtime.catalog.members[&id]
            .target
            .snapshot()
            .unwrap()
            .visible
    );
}

#[test]
fn per_root_correlation_preserves_an_existing_active_input_lease() {
    if isolated("per_root_correlation_preserves_an_existing_active_input_lease") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let first = Window::new(true);
    let second = Window::new(true);
    let (mut runtime, mut peer, mut events, attachment) = broker_runtime(true, false);
    let connection = runtime.active.as_ref().unwrap().identity.connection_id;
    let first_id = authorize(&mut runtime, &first);
    let second_id = authorize(&mut runtime, &second);
    let gate = gates(&mut runtime);
    drain(&mut events);
    let before = runtime.active.as_ref().unwrap().input_snapshot();
    let lease = runtime.state.snapshot().lease;
    assert!(matches!(lease, LeaseState::Held { attachment: held, .. } if held == attachment));
    assert!(peer.commands.try_recv().is_err());
    request(
        &mut runtime,
        connection,
        11,
        first_id,
        WindowAssetKind::Icon,
    );
    let a = started(&gate);
    request(
        &mut runtime,
        connection,
        12,
        second_id,
        WindowAssetKind::Icon,
    );
    let b = started(&gate);
    assert_eq!((a.window, b.window), (first_id, second_id));
    finish(b, 22);
    complete(&mut runtime, 1);
    finish(a, 11);
    complete(&mut runtime, 0);
    let replies = drain(&mut events);
    for (id, window, byte) in [(11, first_id, 11), (12, second_id, 22)] {
        assert!(
            replies.iter().any(|event| matches!(event,
            ServerEvent::WindowAsset { request_id, window_id, asset: WindowAsset::Icon(image) }
                if request_id.get() == id && *window_id == window && image.rgba[0] == byte)),
            "incorrect root/request binding: {replies:?}"
        );
    }
    assert_eq!(
        replies.len(),
        2,
        "metadata must not emit input or lease changes"
    );
    assert_eq!(runtime.state.snapshot().lease, lease);
    assert_eq!(runtime.active.as_ref().unwrap().identity.id, attachment);
    assert_eq!(runtime.active.as_ref().unwrap().input_snapshot(), before);
    assert!(
        peer.commands.try_recv().is_err(),
        "no native input/Release operation"
    );
}

#[test]
fn bounded_slots_and_thumbnail_exclusion_wait_for_real_worker_completion() {
    if isolated("bounded_slots_and_thumbnail_exclusion_wait_for_real_worker_completion") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(true);
    let (mut runtime, mut events, connection) = idle();
    let id = authorize(&mut runtime, &window);
    let gate = gates(&mut runtime);
    drain(&mut events);
    request(&mut runtime, connection, 21, id, WindowAssetKind::Thumbnail);
    let thumbnail = started(&gate);
    request(&mut runtime, connection, 22, id, WindowAssetKind::Thumbnail);
    request(&mut runtime, connection, 21, id, WindowAssetKind::Icon);
    let replies = drain(&mut events);
    rejected(&replies, 22);
    rejected(&replies, 21);
    assert_eq!(runtime.assets.test_pending_len(), 1);
    let mut jobs = vec![thumbnail];
    for request_id in 30..37 {
        request(
            &mut runtime,
            connection,
            request_id,
            id,
            WindowAssetKind::Icon,
        );
        jobs.push(started(&gate));
    }
    request(&mut runtime, connection, 40, id, WindowAssetKind::Icon);
    rejected(&drain(&mut events), 40);
    assert_eq!(runtime.assets.test_pending_len(), 8);
    runtime.assets.cancel(Some(connection), None);
    assert!(jobs.iter().all(|job| job.cancel.cancelled()));
    request(&mut runtime, connection, 41, id, WindowAssetKind::Icon);
    rejected(&drain(&mut events), 41);
    assert_eq!(
        runtime.assets.test_pending_len(),
        8,
        "cancel is not worker exit"
    );
    for job in jobs {
        finish(job, 9);
    }
    complete(&mut runtime, 0);
    let replies = drain(&mut events);
    assert_eq!(replies.len(), 8);
    assert!(
        replies
            .iter()
            .all(|event| matches!(event, ServerEvent::Error { .. }))
    );
    request(&mut runtime, connection, 42, id, WindowAssetKind::Thumbnail);
    finish(started(&gate), 42);
    complete(&mut runtime, 0);
    assert!(
        matches!(&drain(&mut events)[..], [ServerEvent::WindowAsset { request_id, .. }] if request_id.get() == 42)
    );
}

#[test]
fn return_local_fences_late_pixels_and_rejects_new_admission() {
    if isolated("return_local_fences_late_pixels_and_rejects_new_admission") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(true);
    let (mut runtime, mut events, connection) = idle();
    let id = authorize(&mut runtime, &window);
    let gate = gates(&mut runtime);
    drain(&mut events);
    request(&mut runtime, connection, 51, id, WindowAssetKind::Thumbnail);
    let job = started(&gate);
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(52).unwrap(),
            command: Command::ReturnLocal {
                expected_revision: runtime.authority.info().revision,
            },
        },
    });
    assert!(!runtime.authority.allowed());
    assert!(job.cancel.cancelled());
    assert_eq!(runtime.assets.test_pending_len(), 1);
    finish(job, 51);
    complete(&mut runtime, 0);
    request(&mut runtime, connection, 53, id, WindowAssetKind::Icon);
    let replies = drain(&mut events);
    rejected(&replies, 51);
    rejected(&replies, 53);
    assert!(
        !replies
            .iter()
            .any(|event| matches!(event, ServerEvent::WindowAsset { .. }))
    );
    assert!(gate.try_recv().is_err());
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
}

#[test]
fn disconnected_client_and_changed_root_cannot_receive_late_results() {
    if isolated("disconnected_client_and_changed_root_cannot_receive_late_results") {
        return;
    }
    let _desktop = TestDesktop::new();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(true);
    let (mut runtime, mut events, connection) = idle();
    let id = authorize(&mut runtime, &window);
    let gate = gates(&mut runtime);
    drain(&mut events);
    request(&mut runtime, connection, 61, id, WindowAssetKind::Icon);
    let changed = started(&gate);
    runtime.catalog.members.get_mut(&id).unwrap().app_id += 1;
    finish(changed, 61);
    complete(&mut runtime, 0);
    rejected(&drain(&mut events), 61);
    request(&mut runtime, connection, 62, id, WindowAssetKind::Icon);
    let removed = started(&gate);
    let member = runtime.catalog.members.remove(&id).unwrap();
    finish(removed, 62);
    complete(&mut runtime, 0);
    rejected(&drain(&mut events), 62);
    runtime.catalog.members.insert(id, member);
    request(&mut runtime, connection, 63, id, WindowAssetKind::Thumbnail);
    let disconnected = started(&gate);
    runtime.message(Message::Disconnect { connection });
    assert!(disconnected.cancel.cancelled());
    assert_eq!(runtime.assets.test_pending_len(), 1);
    drain(&mut events);
    finish(disconnected, 63);
    complete(&mut runtime, 0);
    assert!(
        drain(&mut events).is_empty(),
        "no reply to a disconnected client"
    );
    assert!(runtime.clients.is_empty());
}
