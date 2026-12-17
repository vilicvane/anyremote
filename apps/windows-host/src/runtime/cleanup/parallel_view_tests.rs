//! Real hidden HWND lifetimes and production selection/cleanup, with isolated
//! input-free media IPC workers. These tests do not claim WGC pixel acceptance.
use super::*;
use windows::core::w;

#[path = "deferred_selection_tests.rs"]
mod deferred_selection_tests;

fn isolated() -> bool {
    use std::{
        os::windows::{io::AsRawHandle, process::CommandExt},
        process::{Command, Stdio},
    };
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
    };
    const CHILD: &str = "ANYREMOTE_PARALLEL_VIEWS_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runtime::cleanup::tests::parallel_view_tests::parallel_views_keep_streams_and_transfer_only_after_actual_cleanup", "--nocapture"])
        .env(CHILD, "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(0x0800_0000).spawn().unwrap();
    // SAFETY: bounded wait on this test's exact retained child, not a PID lookup.
    if unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 30_000) } != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        panic!("isolated parallel-view fixture did not exit");
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: hidden own-thread standard HWND, never shown or activated.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("parallel view fixture"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                90,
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
        // SAFETY: destroy only the fixture's own hidden window on its UI thread.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
fn parallel_views_keep_streams_and_transfer_only_after_actual_cleanup() {
    if isolated() {
        return;
    }
    let _apartment = native::Apartment::new().unwrap();
    let max = media_routes::MAX_VIEWS;
    let mut windows: Vec<_> = (0..=max).map(|_| Window::new()).collect();
    let (mut runtime, peer, mut events, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    // Discard the fixture's simulated broker binding; no native input existed.
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime.state.connect("parallel fixture".into()).unwrap();
    for _ in 1..media_routes::MAX_VIEWS {
        runtime
            .media_routes
            .add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
    }
    let targets: Vec<_> = windows
        .iter()
        .map(|window| runtime.tracker.track(window.0).unwrap())
        .collect();
    for target in &targets {
        runtime.catalog.authorize(target.clone(), false).unwrap();
    }
    while events.try_recv().is_ok() {}
    for (index, target) in targets[..max].iter().enumerate() {
        runtime
            .attach_window(
                connection,
                RequestId::new(100 + index as u64).unwrap(),
                target.id().value(),
            )
            .unwrap();
    }
    assert_eq!(runtime.view_count(), max);
    assert_eq!(runtime.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(runtime.parallel.parked.len(), max - 1);
    assert!(
        runtime
            .attach_window(
                connection,
                RequestId::new(200).unwrap(),
                targets[max].id().value()
            )
            .is_err()
    );
    assert!(
        runtime
            .attach_window(
                connection,
                RequestId::new(201).unwrap(),
                targets[0].id().value()
            )
            .is_err()
    );
    let replies: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            Outbound::Control(ServerEvent::Attached { selected, .. }) => Some(selected),
            _ => None,
        })
        .collect();
    let mut expected_replies = vec![false; max];
    expected_replies[0] = true;
    assert_eq!(replies, expected_replies);

    // Retain a previously observed per-view epoch/sequence without injecting
    // input. Every replay check below executes before any native reset call.
    runtime
        .active
        .as_mut()
        .unwrap()
        .view
        .window_mut()
        .unwrap()
        .input_epoch_floor = 7;
    let reset = |sequence, epoch| InputRequest {
        gesture: None,
        observe_root_drag: None,
        observe_root_resize: false,
        id: RequestId::new(115).unwrap(),
        attachment: 1,
        command: InputCommand::Keyboard {
            sequence,
            events: vec![anyremote_session::KeyboardEvent::KeyboardReset { epoch }],
        },
    };
    assert!(runtime.remember_window_input(&reset(9, 7)).is_err());
    runtime.remember_window_input(&reset(9, 8)).unwrap();

    runtime.state.claim_control(connection, 1).unwrap();
    runtime.state.begin_release(1).unwrap();
    runtime.text.set_cleanup_observation_for_test(1, pending());
    let error = runtime
        .select_view(connection, RequestId::new(120).unwrap(), 2)
        .unwrap_err();
    assert_eq!(control_error_code(&error), ErrorCode::CleanupPending);
    assert!(error.to_string().contains("capture remains active"));
    assert_eq!(runtime.active.as_ref().unwrap().identity.id, 1);
    assert_eq!(
        runtime.state.snapshot().lease,
        LeaseState::Releasing { attachment: 1 }
    );
    runtime
        .text
        .set_cleanup_observation_for_test(1, CleanupResult::Complete);
    runtime
        .select_view(connection, RequestId::new(121).unwrap(), 2)
        .unwrap();
    assert_eq!(runtime.active.as_ref().unwrap().identity.id, 2);
    assert!(runtime.parallel.parked.contains_key(&1));
    runtime
        .select_view(connection, RequestId::new(126).unwrap(), 1)
        .unwrap();
    assert_eq!(
        runtime
            .active
            .as_ref()
            .unwrap()
            .input_snapshot()
            .unwrap()
            .keyboard
            .epoch,
        7
    );
    assert!(runtime.remember_window_input(&reset(9, 8)).is_err());
    assert!(runtime.remember_window_input(&reset(10, 7)).is_err());
    runtime.remember_window_input(&reset(10, 8)).unwrap();
    runtime
        .select_view(connection, RequestId::new(127).unwrap(), 2)
        .unwrap();
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert!(runtime.state.claim_control(connection, 1).is_err());
    assert!(
        runtime
            .begin_viewport(
                connection,
                RequestId::new(122).unwrap(),
                2,
                [320, 180],
                Some(144)
            )
            .is_err()
    );
    assert!(runtime.require_selected(connection, 1).is_err());

    runtime.retire(connection, 2).unwrap();
    assert!(runtime.active.is_none());
    assert_eq!(runtime.state.snapshot().selected_attachment, None);
    assert_eq!(runtime.parallel.parked.len(), max - 1);
    runtime
        .select_view(connection, RequestId::new(223).unwrap(), 3)
        .unwrap();
    assert_eq!(runtime.active.as_ref().unwrap().identity.id, 3);
    while events.try_recv().is_ok() {}
    // Lose the next native target only after its stream was attached. The old
    // controller is cleanly dropped, but creation for this HWND must now fail.
    drop(windows.remove(3));
    assert!(
        runtime
            .select_view(connection, RequestId::new(224).unwrap(), 4)
            .is_err()
    );
    assert!(runtime.active.is_none());
    assert_eq!(runtime.state.snapshot().selected_attachment, None);
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
    assert_eq!(runtime.parallel.parked.len(), max - 1);
    assert!(
        runtime.state.claim_control(connection, 3).is_err(),
        "old input cannot replay after failed selection"
    );
    let replies: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert!(replies.iter().any(|event| matches!(
        event,
        Outbound::Control(ServerEvent::ViewSelectionChanged {
            selected_attachment: None
        })
    )));
    assert!(
        !replies
            .iter()
            .any(|event| matches!(event, Outbound::Control(ServerEvent::ViewSelected { .. })))
    );
    runtime
        .select_view(connection, RequestId::new(225).unwrap(), 3)
        .unwrap();
    runtime.disconnect(connection);
    assert_eq!(runtime.view_count(), 0);
    assert!(runtime.state.snapshot().attachments.is_empty());
    drop(runtime);
}
