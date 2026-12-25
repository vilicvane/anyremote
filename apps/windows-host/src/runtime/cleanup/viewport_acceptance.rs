//! Native admission/rollback checks. The idle worker intentionally produces no
//! pixels: these tests never stand in for the separate real-WGC acceptance.
use super::*;
use windows::{Win32::Foundation::HWND, core::w};

#[path = "window_mode_tests.rs"]
mod window_mode_tests;

struct OwnedWindow(HWND);

impl OwnedWindow {
    fn new(visible: bool) -> Self {
        // SAFETY: this thread creates and owns an ordinary STATIC window. The
        // non-VM test leaves it hidden; the VM-only tests never activate it.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("AnyRemote viewport rollback oracle"),
                WS_OVERLAPPEDWINDOW,
                80,
                80,
                420,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        if visible {
            // SAFETY: only the newly created fixture HWND is shown, without focus.
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        }
        Self(hwnd)
    }
}

impl Drop for OwnedWindow {
    fn drop(&mut self) {
        // SAFETY: the fixture is destroyed on its creating thread, after Runtime.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn window_runtime(
    window: &OwnedWindow,
) -> (Runtime, mpsc::Receiver<Outbound>, u64, u64, WindowSnapshot) {
    let (mut runtime, peer, received, _) = broker_runtime(false, false);
    // APP input is local; this removes only the inert test supervisor. No
    // elevated process or native input has been launched by the fixture.
    runtime.input_broker.take();
    drop(peer);
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime.state.connect("viewport oracle".into()).unwrap();
    assert!(runtime.clients.contains_key(&connection));
    let target = runtime.tracker.track(window.0).unwrap();
    let previous = target.snapshot().unwrap();
    runtime.catalog.authorize(target.clone(), false).unwrap();
    let members = runtime.catalog.family(target.id().value()).unwrap();
    let identity = runtime
        .state
        .attach(
            connection,
            ViewTarget::Window {
                app_id: members[0].app_id,
                window_id: target.id().value(),
            },
        )
        .unwrap();
    let attachment = identity.id;
    let stream = WindowStream::new(
        identity.clone(),
        &target,
        &members,
        runtime.worker.clone(),
        false,
    )
    .unwrap();
    runtime
        .media_routes
        .bind(attachment, &runtime.worker)
        .unwrap();
    runtime.active = Some(ActiveAttachment {
        identity,
        view: ViewResources::Window(Box::new(WindowView {
            input: InputController::new(target.clone()).unwrap(),
            drag_visual_press: None,
            pending_thread_drag: None,
            deferred_close_retirement: None,
            input_epoch_floor: 0,
            target,
            previous: previous.clone(),
            family_foreground: false,
            stream,
        })),
    });
    (runtime, received, connection, attachment, previous)
}

fn request(runtime: &mut Runtime, connection: u64, attachment: u64, id: u64) {
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command: Command::SetWindowViewport {
                workspace: None,
                attachment,
                size: [640, 400],
                dpi: 96,
            },
        },
    });
}

#[test]
fn exchange_requires_a_live_selected_binding_and_source_opt_in_even_without_input_focus() {
    let source = OwnedWindow::new(false);
    let (mut host, _events, connection, attachment, _) = window_runtime(&source);
    let exchange = anyremote_session::exchange::Request {
        attachment,
        operation: 1,
        direction: anyremote_session::exchange::Direction::Push,
        drop_client_point: None,
    };
    let begin = |host: &mut Runtime, connection, request| {
        let (reply, mut result) = oneshot::channel();
        host.message(Message::BeginExchange {
            connection,
            request,
            reply,
        });
        result.try_recv().unwrap()
    };
    assert!(begin(&mut host, connection, exchange).is_none());
    host.clipboard_exchange.enabled = true;
    assert!(begin(&mut host, connection + 1, exchange).is_none());
    assert!(
        begin(
            &mut host,
            connection,
            anyremote_session::exchange::Request {
                attachment: attachment + 1,
                ..exchange
            }
        )
        .is_none()
    );
    assert_eq!(host.state.snapshot().lease, LeaseState::Available);
    let permit = begin(&mut host, connection, exchange)
        .expect("an explicitly authorized view can transfer while unfocused");
    assert!(begin(&mut host, connection, exchange).is_none());
    assert!(host.exchange_current(connection, exchange));
    let selected = host.active.take();
    host.reconcile_exchange();
    assert!(!host.exchange_current(connection, exchange));
    host.active = selected;
    assert!(!host.exchange_current(connection, exchange));
    drop(permit);
}

fn drain(receiver: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| receiver.try_recv().ok())
        .map(|outbound| match outbound {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}

fn pump_fixture_messages() {
    let mut message = MSG::default();
    // SAFETY: only this test thread's window/tracker message queue is dispatched.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn observe_fixture(runtime: &mut Runtime) {
    // A just-created tracker/catalog is not an observed Runtime. In particular,
    // refresh_family may observe a new native revision after discover's result.
    // Follow the ordinary actor's observation recovery before sending the one
    // request; never accept StateChanged as the expected hidden-window result.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        pump_fixture_messages();
        runtime.observe();
        if runtime.observation_recovery.is_none()
            && runtime.catalog_fault.is_none()
            && runtime.observed == runtime.tracker.revision()
        {
            return;
        }
        assert!(Instant::now() < deadline, "fixture catalog did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn hidden_viewport_request_is_correlated_rejection_without_native_mutation() {
    const CHILD: &str = "ANYREMOTE_HIDDEN_VIEWPORT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        use std::{os::windows::process::CommandExt, process::Command};
        // InputController and recover_pending intentionally share a process /
        // desktop singleton. Isolate this real APP controller from the sibling
        // cleanup tests which need to observe an empty quarantine concurrently.
        // Re-exec this one fixed test; no visible HWND, global input or VM action.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::cleanup::tests::viewport_acceptance::hidden_viewport_request_is_correlated_rejection_without_native_mutation",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated hidden viewport test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = OwnedWindow::new(false);
    let (mut runtime, mut receiver, connection, attachment, before) = window_runtime(&window);
    drain(&mut receiver);
    request(&mut runtime, connection, attachment, 810);
    let replies = drain(&mut receiver);
    assert!(
        replies.iter().any(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
        if request_id.get() == 810 && error.code == ErrorCode::InvalidRequest
            && error.message.contains("source window is not visible"))),
        "unexpected replies: {replies:?}"
    );
    assert!(
        !replies
            .iter()
            .any(|event| matches!(event, ServerEvent::WindowViewport { .. }))
    );
    assert!(!runtime.viewport.busy());
    let after = runtime
        .active
        .as_ref()
        .unwrap()
        .view
        .window()
        .unwrap()
        .target
        .snapshot()
        .unwrap();
    assert_eq!(after.window, before.window);
    assert_eq!(after.client, before.client);
    assert_eq!(after.dpi, before.dpi);
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
}

fn require_native_lab() {
    use windows::{
        Win32::System::SystemInformation::{ComputerNamePhysicalNetBIOS, GetComputerNameExW},
        core::PWSTR,
    };
    let mut name = [0u16; 256];
    let mut length = name.len() as u32;
    // SAFETY: use the OS computer name, not a caller-controlled environment flag.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalNetBIOS,
            Some(PWSTR(name.as_mut_ptr())),
            &mut length,
        )
        .unwrap();
    }
    let name = String::from_utf16(&name[..length as usize]).unwrap();
    assert!(
        ["ANYREMOTE-LAB", "ANYREMOTE-A9457", "ANYREMOTE-ID4"]
            .iter()
            .any(|expected| name.eq_ignore_ascii_case(expected)),
        "visible viewport oracle requires the dedicated lab VM"
    );
}

fn assert_restored(runtime: &mut Runtime, before: &WindowSnapshot) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut previous_cleanup = None;
    loop {
        // Restoration posts at most one asynchronous native write. Observe its
        // actual completion; a Pending result is not a failed cleanup proof.
        pump_fixture_messages();
        runtime.observe_authority().unwrap();
        let cleanup = runtime.poll_cleanup(true);
        if previous_cleanup.as_ref() != Some(&cleanup) {
            eprintln!(
                "viewport restoration cleanup: {cleanup:?}; lease={:?}; restoring={}; resize_completed={}; authority={:?}",
                runtime.state.snapshot().lease,
                runtime.viewport.restoring(),
                runtime.viewport.resize_completed(),
                runtime.authority.info(),
            );
            previous_cleanup = Some(cleanup.clone());
        }
        if cleanup == CleanupResult::Complete {
            break;
        }
        if Instant::now() >= deadline {
            let actual = runtime
                .tracker
                .track(before.hwnd)
                .and_then(|target| target.snapshot());
            panic!(
                "native placement restoration timed out: cleanup={cleanup:?}; lease={:?}; restoring={}; resize_completed={}; placement_authority={:?}; authority={:?}; before={before:?}; actual={actual:?}",
                runtime.state.snapshot().lease,
                runtime.viewport.restoring(),
                runtime.viewport.resize_completed(),
                runtime.authority.check_placement_cleanup(),
                runtime.authority.info(),
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!runtime.viewport.restoring());
    let after = runtime
        .tracker
        .track(before.hwnd)
        .unwrap()
        .snapshot()
        .unwrap();
    assert_eq!(after.window, before.window);
    assert_eq!(after.client, before.client);
    assert_eq!(after.dpi, before.dpi);
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
}

fn prepare_visible_runtime(runtime: &mut Runtime) {
    // These tests are already behind the native lab-machine guard. Placement
    // rollback requires the actual initial session/logon/connection baseline;
    // the inert cleanup tests' synthetic input grant is intentionally insufficient.
    runtime.authority = Authority::new(None).unwrap();
    assert!(runtime.authority.allowed());
    runtime.observe_authority().unwrap();
    assert!(runtime.authority.check_placement_cleanup().unwrap());
}

fn progress_native_request(runtime: &mut Runtime) {
    // The resize worker can be inside this thread's real window procedure.
    // Never sleep until the viewport deadline while withholding its message pump.
    pump_fixture_messages();
    runtime.observe_authority().unwrap();
    runtime.observe();
    runtime.advance_viewport();
}

#[test]
#[ignore = "visible HWND; run only in the dedicated lab VM, no WGC success claim"]
fn visible_viewport_without_pixels_times_out_once_and_restores_placement() {
    require_native_lab();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = OwnedWindow::new(true);
    let (mut runtime, mut receiver, connection, attachment, before) = window_runtime(&window);
    prepare_visible_runtime(&mut runtime);
    observe_fixture(&mut runtime);
    drain(&mut receiver);
    request(&mut runtime, connection, attachment, 811);
    assert!(runtime.viewport.busy());
    assert!(!drain(&mut receiver).iter().any(|event| matches!(
        event,
        ServerEvent::WindowViewport { .. } | ServerEvent::Error { .. }
    )));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut replies = Vec::new();
    while runtime.active.is_some() {
        progress_native_request(&mut runtime);
        replies.extend(drain(&mut receiver));
        assert!(
            Instant::now() < deadline,
            "viewport failed to expire its observation budget"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        replies
            .iter()
            .filter(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
        if request_id.get() == 811 && error.message.contains("timed out")))
            .count(),
        1
    );
    assert!(
        !replies
            .iter()
            .any(|event| matches!(event, ServerEvent::WindowViewport { .. }))
    );
    assert!(runtime.active.is_none());
    assert_restored(&mut runtime, &before);
    drain(&mut receiver);
    runtime.advance_viewport();
    assert!(
        drain(&mut receiver).is_empty(),
        "timeout cannot emit another result"
    );
}

#[test]
#[ignore = "visible HWND; run only in the dedicated lab VM, no WGC success claim"]
fn detach_during_viewport_frame_wait_restores_without_a_success_reply() {
    require_native_lab();
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = OwnedWindow::new(true);
    let (mut runtime, mut receiver, connection, attachment, before) = window_runtime(&window);
    prepare_visible_runtime(&mut runtime);
    observe_fixture(&mut runtime);
    drain(&mut receiver);
    request(&mut runtime, connection, attachment, 812);
    assert!(runtime.viewport.busy());
    // A visible resize alone does not prove the worker's native return or the
    // actor's settled mapping. Require the actual Frame stage before detaching;
    // there are still no captured pixels in this deliberately idle worker.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        progress_native_request(&mut runtime);
        let replies = drain(&mut receiver);
        assert!(
            !replies.iter().any(|event| matches!(
                event,
                ServerEvent::Error { .. } | ServerEvent::WindowViewport { .. }
            )),
            "unexpected replies: {replies:?}"
        );
        let target = &runtime
            .active
            .as_ref()
            .unwrap()
            .view
            .window()
            .unwrap()
            .target;
        let actual = target.snapshot().unwrap();
        let dpi = native::monitor_dpi(target).unwrap();
        let expected = [640, 400].map(|axis| (axis * dpi / 96).clamp(64, 8192));
        if [actual.client.width(), actual.client.height()] == expected
            && runtime.viewport.frame_waiting()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native resize did not reach the requested extent and frame wait: actual={actual:?}; expected={expected:?}; frame_waiting={}",
            runtime.viewport.frame_waiting(),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = runtime.retire(connection, attachment).unwrap();
    let replies = drain(&mut receiver);
    assert_eq!(
        replies
            .iter()
            .filter(|event| matches!(event,
        ServerEvent::Error { request_id, error, .. }
        if request_id.get() == 812 && error.code == ErrorCode::SourceClosed))
            .count(),
        1
    );
    assert!(
        !replies
            .iter()
            .any(|event| matches!(event, ServerEvent::WindowViewport { .. }))
    );
    assert_restored(&mut runtime, &before);
}
