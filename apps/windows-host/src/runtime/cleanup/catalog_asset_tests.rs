//! Actor lifecycle tests use real HWND lifetimes on a private desktop and the actual
//! worker/channel/event path. Only native asset acquisition is controlled; the
//! minimized-root admission and identity checks are real. Each child runs a
//! fresh UI thread on a non-input desktop and joins it before closing that
//! desktop. It never switches the user's input desktop. Same-desktop native
//! notifications still arrive asynchronously, including the Runtime's own
//! display-observer window creation. These are not WGC, IME or input acceptance
//! tests.
use super::native_test_desktop::location_marker;
use super::*;
use anyremote_session::{WindowAsset, WindowAssetKind, WindowBitmap, WindowPng};
use std::sync::{Arc, mpsc as channel};
use windows::{
    Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject},
    core::w,
};

const BUDGET: Duration = Duration::from_secs(5);

fn run(body: impl FnOnce() + Send + 'static) {
    super::native_test_desktop::run(move || {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: opt out only this fresh private fixture thread, before its
        // first WM_CREATE. This suite never tests IME. Implicit TSF UI otherwise
        // adds unrelated asynchronous discovery events and desktop references.
        assert!(unsafe { ImmDisableIME(0) }.as_bool());
        body();
    });
}

#[derive(Debug)]
enum CatalogMarker {
    Create,
    Name,
}

fn catalog_marker(tracker: &WindowTracker, marker: &TrackedWindow, kind: CatalogMarker) {
    let event = match kind {
        CatalogMarker::Create => EVENT_OBJECT_CREATE,
        CatalogMarker::Name => EVENT_OBJECT_NAMECHANGE,
    };
    let prior = marker.snapshot().unwrap().input_revision;
    // SAFETY: the unchanged hidden marker belongs to this private UI thread.
    // watch.rs has separate hooks per event type: use the SAME type and source
    // thread to order earlier fixture notifications, not a location substitute.
    unsafe {
        windows::Win32::UI::Accessibility::NotifyWinEvent(event, marker.hwnd(), OBJID_WINDOW.0, 0)
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let revision = tracker.revision();
        match marker.snapshot() {
            Ok(snapshot) if snapshot.input_revision > prior => return,
            Ok(_) | Err(anyremote_windows_control::Error::StateChanged) => {}
            Err(error) => panic!("catalog marker identity lost: {error:?}"),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "catalog {kind:?} marker not observed");
        tracker.wait_for_change(revision, Some(remaining)).unwrap();
    }
}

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

    fn owned(owner: &Self) -> Self {
        // SAFETY: a real owned popup on this fixture's private non-input
        // desktop. It cannot appear on or activate the user's input desktop.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("AnyRemote private owned catalog fixture"),
                WS_POPUP | WS_VISIBLE,
                50,
                50,
                100,
                80,
                Some(owner.0),
                None,
                None,
                None,
            )
            .unwrap()
        })
    }

    fn independent() -> Self {
        // SAFETY: this visible independent root exists only on the private
        // non-input desktop. NOACTIVATE prevents activation even there.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("AnyRemote private managed catalog fixture"),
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
        })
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
    match kind {
        WindowAssetKind::Icon => WindowAsset::Icon(WindowBitmap {
            width: 1,
            height: 1,
            rgba: vec![byte, 0, 0, 255],
        }),
        WindowAssetKind::Thumbnail => {
            let mut png = Vec::new();
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[byte, 0, 0, 255]).unwrap();
            writer.finish().unwrap();
            WindowAsset::Thumbnail(WindowPng {
                width: 1,
                height: 1,
                png,
            })
        }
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
    // A grant change is not a native WinEvent. Production startup grants all
    // seeds before its first observation; this incremental fixture must also
    // invalidate the sealed catalog, just as managed-grant changes do.
    runtime.observed = 0;
    settle(runtime);
    assert_eq!(runtime.announced[&id].window_id, id);
    id
}

fn managed_grant(runtime: &mut Runtime, target: &TrackedWindow) -> u64 {
    assert_eq!(target.snapshot().unwrap().pid, std::process::id());
    let app = runtime.catalog.reserve_managed().unwrap();
    runtime
        .catalog
        .update_managed(
            app,
            vec![native::ProcessLease::open(std::process::id()).unwrap()],
        )
        .unwrap();
    runtime.observed = 0;
    settle(runtime);
    let id = target.id().value();
    assert_eq!(runtime.catalog.members[&id].app_id, app);
    assert_eq!(runtime.catalog.members[&id].target.id(), target.id());
    assert_eq!(runtime.catalog.members[&id].role, WindowRole::Independent);
    assert_eq!(runtime.announced[&id].app_id, app);
    app
}

fn asset_replies(runtime: &Runtime, events: Vec<ServerEvent>, roots: &[u64]) -> Vec<ServerEvent> {
    events
        .into_iter()
        .filter_map(|event| match event {
            ServerEvent::WindowChanged { window, .. } => {
                assert!(
                    roots.contains(&window.window_id),
                    "unrelated change: {window:?}"
                );
                assert_eq!(runtime.announced.get(&window.window_id), Some(&window));
                None
            }
            event => Some(event),
        })
        .collect()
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
fn idle() -> (Runtime, mpsc::Receiver<Outbound>, u64, Window) {
    // Create before WindowTracker installs its hooks, so the marker's own
    // constructor notification cannot race its initial immutable snapshot.
    let marker = Window::new(false);
    let (mut runtime, peer, received, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime
        .state
        .connect("catalog asset oracle".into())
        .unwrap();
    assert!(runtime.clients.contains_key(&connection));
    let target = runtime.tracker.track(marker.0).unwrap();
    // Runtime constructs DisplayNotice after WindowTracker has installed its
    // CREATE hook. Drain that real constructor event before catalog admission.
    // Retain the marker through the case: early destruction adds another event.
    catalog_marker(&runtime.tracker, &target, CatalogMarker::Create);
    (runtime, received, connection, marker)
}

#[test]
fn applied_source_frame_style_emits_window_changed_without_resize_or_relisting() {
    if isolated("applied_source_frame_style_emits_window_changed_without_resize_or_relisting") {
        return;
    }
    run(applied_source_frame_style);
}

fn applied_source_frame_style() {
    let _dpi = native::PhysicalPixels::new().unwrap();
    let (mut runtime, mut events, _, _marker) = idle();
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
                    ServerEvent::WindowChanged { window, .. }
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
    run(admission);
}

fn admission() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(false);
    let owned = Window::owned(&window);
    let (mut runtime, mut events, connection, _marker) = idle();
    let gate = gates(&mut runtime);
    let id = authorize(&mut runtime, &window);
    let owned_id = runtime.tracker.track(owned.0).unwrap().id().value();
    let member = &runtime.catalog.members[&owned_id];
    assert_eq!(member.role, WindowRole::Owned);
    assert_eq!(member.parent, Some(id));
    assert_eq!(member.app_id, runtime.catalog.members[&id].app_id);
    drain(&mut events);
    request(&mut runtime, connection, 1, id, WindowAssetKind::Icon);
    request(
        &mut runtime,
        connection,
        2,
        id + 100_000,
        WindowAssetKind::Icon,
    );
    // Reconcile again inside admission: the real owner relationship, unlike a
    // patched Member.role cache, must remain owned after native discovery.
    runtime.observed = 0;
    request(&mut runtime, connection, 3, owned_id, WindowAssetKind::Icon);
    assert_eq!(runtime.catalog.members[&owned_id].role, WindowRole::Owned);
    let replies = drain(&mut events);
    for request_id in 1..=3 {
        rejected(&replies, request_id);
    }
    assert!(
        replies.iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
            if request_id.get() == 3
                && error.message == "window is not an authorized directory root")),
        "owned window admission replies: {replies:?}; observed={}, tracker={}, recovery={}, fault={:?}",
        runtime.observed,
        runtime.tracker.revision(),
        runtime.observation_recovery.is_some(),
        runtime.catalog_fault
    );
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
    run(correlation);
}

fn correlation() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let first = Window::new(true);
    let second = Window::new(true);
    let marker = Window::new(false);
    let (mut runtime, mut peer, mut events, attachment) = broker_runtime(true, false);
    let marker_target = runtime.tracker.track(marker.0).unwrap();
    catalog_marker(&runtime.tracker, &marker_target, CatalogMarker::Create);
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
    // Force an actual directory observation while both asset workers are
    // pending. It may emit WindowChanged, but never input/lease transitions.
    // SAFETY: mutate only the title of our own hidden window, with no input.
    unsafe { SetWindowTextW(first.0, w!("Catalog title changed while assets pending")).unwrap() };
    catalog_marker(&runtime.tracker, &marker_target, CatalogMarker::Name);
    assert_ne!(runtime.observed, runtime.tracker.revision());
    finish(b, 22);
    complete(&mut runtime, 1);
    finish(a, 11);
    complete(&mut runtime, 0);
    let replies = drain(&mut events);
    assert!(replies.iter().any(|event| matches!(event,
        ServerEvent::WindowChanged { window, .. }
            if window.window_id == first_id
                && window.title == "Catalog title changed while assets pending")));
    let replies = asset_replies(&runtime, replies, &[first_id, second_id]);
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
        "only the two correlated assets and scoped directory observations are allowed"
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
    run(bounded_slots);
}

fn bounded_slots() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(true);
    let (mut runtime, mut events, connection, _marker) = idle();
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
    let replies = asset_replies(&runtime, drain(&mut events), &[id]);
    assert_eq!(replies.len(), 8);
    for request_id in std::iter::once(21).chain(30..37) {
        rejected(&replies, request_id);
    }
    request(&mut runtime, connection, 42, id, WindowAssetKind::Thumbnail);
    finish(started(&gate), 42);
    complete(&mut runtime, 0);
    let replies = asset_replies(&runtime, drain(&mut events), &[id]);
    assert!(
        matches!(&replies[..], [ServerEvent::WindowAsset { request_id, .. }] if request_id.get() == 42)
    );
}

#[test]
fn return_local_fences_late_pixels_and_rejects_new_admission() {
    if isolated("return_local_fences_late_pixels_and_rejects_new_admission") {
        return;
    }
    run(return_local);
}

fn return_local() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::new(true);
    let (mut runtime, mut events, connection, _marker) = idle();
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
    run(late_results);
}

fn late_results() {
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = Window::independent();
    let (mut runtime, mut events, connection, marker) = idle();
    let target = runtime.tracker.track(window.0).unwrap();
    let id = target.id().value();
    let first_app = managed_grant(&mut runtime, &target);
    let gate = gates(&mut runtime);
    drain(&mut events);
    request(&mut runtime, connection, 61, id, WindowAssetKind::Icon);
    let changed = started(&gate);
    // Real managed lifecycle methods change the grant while preserving both
    // the catalog's APP high-water mark and the native HWND identity.
    runtime.catalog.retire_managed(first_app);
    let second_app = managed_grant(&mut runtime, &target);
    assert!(second_app > first_app);
    // Reconcile once more inside completion: it cannot restore the old grant.
    let reconciled_floor = runtime.tracker.revision();
    runtime.observed = 0;
    finish(changed, 61);
    complete(&mut runtime, 0);
    assert!(runtime.observed >= reconciled_floor);
    assert_eq!(runtime.catalog.members[&id].app_id, second_app);
    assert_eq!(runtime.catalog.members[&id].target.id(), target.id());
    let replies = drain(&mut events);
    rejected(&replies, 61);
    assert!(replies.iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
            if request_id.get() == 61 && error.message == "window authorization changed")));
    // Completion seals a successful observation, not all future WinEvents.
    // Prove that a later real notification cannot invalidate the grant-change
    // rejection or native identity just asserted; no operation is replayed.
    let completed_revision = runtime.observed;
    let marker_target = runtime.tracker.track(marker.0).unwrap();
    location_marker(&runtime.tracker, &marker_target);
    assert!(runtime.tracker.revision() > completed_revision);
    assert_eq!(runtime.observed, completed_revision);
    assert_eq!(runtime.catalog.members[&id].app_id, second_app);
    assert_eq!(runtime.catalog.members[&id].target.id(), target.id());
    request(&mut runtime, connection, 62, id, WindowAssetKind::Icon);
    let removed = started(&gate);
    runtime.catalog.retire_managed(second_app);
    runtime.observed = 0;
    settle(&mut runtime);
    assert!(removed.cancel.cancelled());
    assert_eq!(
        runtime.assets.test_pending_len(),
        1,
        "cancel is not completion"
    );
    runtime.observed = 0;
    finish(removed, 62);
    complete(&mut runtime, 0);
    target.validate().unwrap();
    assert!(!runtime.catalog.members.contains_key(&id));
    rejected(&drain(&mut events), 62);
    let third_app = managed_grant(&mut runtime, &target);
    assert!(third_app > second_app);
    drain(&mut events);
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
