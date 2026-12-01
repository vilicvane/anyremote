//! Exercise application admission through the actor on a private desktop.
//! Native launch success and installed inventory parsing have their own tests.
use super::*;
use crate::applications::LaunchGrants;
use anyremote_session::InputDesktopState;

fn run(name: &str, body: fn()) {
    if !super::native_test_desktop::isolated(&format!(
        "runtime::cleanup::tests::app_grant_tests::{name}"
    )) {
        super::native_test_desktop::run(body);
    }
}
fn idle(launch_by_path: bool) -> (Runtime, mpsc::Receiver<Outbound>, u64) {
    let (mut runtime, peer, events, _) = broker_runtime(false, false);
    runtime.input_broker.take();
    drop(peer);
    runtime.state = SessionState::new(1).unwrap();
    let connection = runtime
        .state
        .connect("application admission oracle".into())
        .unwrap();
    assert!(runtime.clients.contains_key(&connection));
    runtime.applications = Applications::new(
        None,
        0,
        WAKE,
        LaunchGrants {
            app_search: false,
            launch_by_path,
        },
    )
    .unwrap();
    (runtime, events, connection)
}
fn control(runtime: &mut Runtime, connection: u64, id: u64, command: Command) {
    runtime.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command,
        },
    });
}
fn drain(events: &mut mpsc::Receiver<Outbound>) -> Vec<ServerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| match event {
            Outbound::Control(event) | Outbound::Input(event) => event,
        })
        .collect()
}
fn missing_image() -> String {
    let path = std::env::temp_dir().join(format!(
        "anyremote-no-launch-{}-{}.exe",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    assert!(!path.exists());
    path.to_str().unwrap().to_owned()
}
fn error(events: &[ServerEvent], id: u64, code: ErrorCode) {
    assert!(
        matches!(events, [ServerEvent::Error { request_id, attachment: None, error }]
        if request_id.get() == id && error.code == code),
        "{events:?}"
    );
}
fn empty(runtime: &Runtime) {
    assert!(runtime.applications.apps().is_empty());
    assert!(runtime.active.is_none());
    assert!(runtime.state.snapshot().attachments.is_empty());
    assert_eq!(runtime.state.snapshot().lease, LeaseState::Available);
}

#[test]
fn disabled_grants_and_unknown_ids_do_not_refresh_jobs_or_reserve_app_identity() {
    run(
        "disabled_grants_and_unknown_ids_do_not_refresh_jobs_or_reserve_app_identity",
        || {
            let (mut runtime, mut events, connection) = idle(false);
            let fault = Runtime::failure(ErrorCode::Platform, "retained lifecycle fault");
            runtime.application_fault = Some(fault.clone());
            control(&mut runtime, connection, 1, Command::ListLaunchers);
            assert!(matches!(&drain(&mut events)[..], [ServerEvent::Launchers {
            request_id, launcher_icons: true, app_search: false, launch_by_path: false, launchers,
        }] if request_id.get() == 1 && launchers.is_empty()));
            for (id, command, code) in [
                (
                    2,
                    Command::SearchApplications {
                        query: "Editor".into(),
                    },
                    ErrorCode::Unavailable,
                ),
                (
                    3,
                    Command::LaunchExecutable {
                        workspace: None,
                        path: missing_image(),
                    },
                    ErrorCode::Unavailable,
                ),
                (
                    4,
                    Command::LaunchApp {
                        workspace: None,
                        launcher_id: "unknown-local-id".into(),
                    },
                    ErrorCode::UnknownLauncher,
                ),
            ] {
                control(&mut runtime, connection, id, command);
                error(&drain(&mut events), id, code);
                assert_eq!(
                    runtime.application_fault,
                    Some(fault.clone()),
                    "read-only/denied request refreshed native jobs"
                );
                empty(&runtime);
            }
            assert_eq!(runtime.catalog.reserve_managed().unwrap(), 1);
            runtime.catalog.retire_managed(1);
        },
    );
}

#[test]
fn granted_path_failure_retires_reserved_identity_without_reporting_a_launch() {
    run(
        "granted_path_failure_retires_reserved_identity_without_reporting_a_launch",
        || {
            let (mut runtime, mut events, connection) = idle(true);
            control(&mut runtime, connection, 10, Command::ListLaunchers);
            assert!(matches!(&drain(&mut events)[..], [ServerEvent::Launchers {
            request_id, app_search: false, launch_by_path: true, ..
        }] if request_id.get() == 10));
            control(
                &mut runtime,
                connection,
                11,
                Command::LaunchExecutable {
                    workspace: None,
                    path: missing_image(),
                },
            );
            let replies = drain(&mut events);
            assert!(
                matches!(&replies[..], [ServerEvent::Error { request_id, attachment: None, .. }]
            if request_id.get() == 11),
                "{replies:?}"
            );
            empty(&runtime);
            assert!(
                runtime.catalog.update_managed(1, Vec::new()).is_err(),
                "failed launch retained its authorization"
            );
            assert_eq!(
                runtime.catalog.reserve_managed().unwrap(),
                2,
                "failure must follow the actual shared reservation path"
            );
            runtime.catalog.retire_managed(2);
            control(&mut runtime, connection, 12, Command::Status);
            assert!(
                matches!(&drain(&mut events)[..], [ServerEvent::Status { request_id, .. }]
            if request_id.get() == 12)
            );
        },
    );
}

#[test]
fn desktop_and_session_retirement_precede_application_admission() {
    run(
        "desktop_and_session_retirement_precede_application_admission",
        || {
            for return_local in [false, true] {
                let (mut runtime, mut events, connection) = idle(true);
                if return_local {
                    let expected_revision = runtime.authority.info().revision;
                    control(
                        &mut runtime,
                        connection,
                        20,
                        Command::ReturnLocal { expected_revision },
                    );
                    assert!(!runtime.authority.allowed());
                } else {
                    runtime
                        .input_desktop
                        .test_set_state(InputDesktopState::Unknown);
                    runtime.observe_input_desktop(false).unwrap();
                    assert!(!runtime.ordinary_desktop_ready());
                }
                drain(&mut events);
                for (id, command) in [
                    (
                        21,
                        Command::SearchApplications {
                            query: "Editor".into(),
                        },
                    ),
                    (
                        22,
                        Command::LaunchExecutable {
                            workspace: None,
                            path: missing_image(),
                        },
                    ),
                    (
                        23,
                        Command::LaunchApp {
                            workspace: None,
                            launcher_id: "unknown-local-id".into(),
                        },
                    ),
                ] {
                    control(&mut runtime, connection, id, command);
                    error(&drain(&mut events), id, ErrorCode::SessionUnavailable);
                    empty(&runtime);
                }
                assert_eq!(runtime.catalog.reserve_managed().unwrap(), 1);
                runtime.catalog.retire_managed(1);
            }
        },
    );
}

#[test]
fn disconnected_request_cannot_consume_a_locally_granted_launch() {
    run(
        "disconnected_request_cannot_consume_a_locally_granted_launch",
        || {
            let (mut runtime, mut events, connection) = idle(true);
            runtime.message(Message::Disconnect { connection });
            drain(&mut events);
            control(
                &mut runtime,
                connection,
                30,
                Command::LaunchExecutable {
                    workspace: None,
                    path: missing_image(),
                },
            );
            assert!(drain(&mut events).is_empty());
            assert!(runtime.clients.is_empty());
            empty(&runtime);
            assert_eq!(runtime.catalog.reserve_managed().unwrap(), 1);
            runtime.catalog.retire_managed(1);
        },
    );
}

#[test]
fn desktop_window_is_listed_only_while_granted_and_cannot_be_closed_as_a_managed_app() {
    run(
        "desktop_window_is_listed_only_while_granted_and_cannot_be_closed_as_a_managed_app",
        || {
            // SAFETY: run() placed this thread on its private, non-input desktop.
            // This standard test window is destroyed by its creating thread.
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::w!("STATIC"),
                    windows::core::w!("AnyRemote external application"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    30,
                    30,
                    320,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let (mut runtime, mut events, connection) = idle(false);
            let target = runtime.tracker.track(window).unwrap();
            let native_id = target.id().value();
            runtime.observe();
            assert!(!runtime.catalog.members.contains_key(&native_id));

            runtime.desktop_authorized = true;
            // As at startup, the ordinary desktop is known but has not yet
            // finished confirming the new revision. No HWND event is required.
            runtime.desktop_ready_revision = None;
            runtime.confirm_input_desktop();
            assert!(
                runtime.ordinary_desktop_ready(),
                "desktop readiness requires the original input desktop"
            );
            control(&mut runtime, connection, 41, Command::ListWindows);
            let messages = drain(&mut events);
            let app = messages
                .iter()
                .find_map(|event| match event {
                    ServerEvent::Windows {
                        request_id,
                        windows,
                    } if request_id.get() == 41 => windows
                        .iter()
                        .find(|w| w.window_id == native_id && w.role == WindowRole::Independent)
                        .map(|w| w.app_id),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!("the visible window {native_id} was absent: {messages:?}")
                });
            assert!(messages.iter().any(|e| matches!(e, ServerEvent::WindowOpened { window } if window.window_id == native_id)));
            assert_eq!(runtime.catalog.family(native_id).unwrap().len(), 1);
            assert!(!runtime.applications.contains(app));
            control(
                &mut runtime,
                connection,
                42,
                Command::CloseApp { app_id: app },
            );
            error(&drain(&mut events), 42, ErrorCode::UnknownApp);

            runtime
                .input_desktop
                .test_set_state(InputDesktopState::Unknown);
            runtime.observe_input_desktop(false).unwrap();
            control(&mut runtime, connection, 43, Command::ListWindows);
            let messages = drain(&mut events);
            assert!(messages.iter().any(
                |e| matches!(e, ServerEvent::WindowClosed { window_id } if *window_id == native_id)
            ));
            assert!(messages.iter().any(|e| matches!(e, ServerEvent::Windows {request_id,windows} if request_id.get()==43 && windows.iter().all(|w| w.window_id != native_id))));
            // SAFETY: this window still belongs to the fixture; CloseApp did not touch it.
            unsafe { DestroyWindow(window).unwrap() };
        },
    );
}

#[test]
fn pending_first_launch_never_survives_disconnect_or_allocates_an_app() {
    run(
        "pending_first_launch_never_survives_disconnect_or_allocates_an_app",
        || {
            let (mut runtime, mut events, connection) = idle(true);
            runtime.workspace_drag = true;
            runtime.viewport.await_test_frame(connection, 1);
            let command = Command::LaunchExecutable {
                path: missing_image(),
                workspace: Some(anyremote_session::ViewerWorkspace {
                    anchor_origin: [0, 0],
                    monitors: vec![anyremote_session::WorkspaceMonitor {
                        bounds: [0, 0, 3840, 2160],
                        work: [0, 0, 3840, 2064],
                        dpi: 192,
                    }],
                }),
            };
            control(&mut runtime, connection, 5, command.clone());
            assert!(runtime.workspace_launch.is_some());
            assert!(drain(&mut events).is_empty());
            control(&mut runtime, connection, 6, command);
            assert!(
                matches!(&drain(&mut events)[..], [ServerEvent::Error { request_id, .. }] if request_id.get()==6)
            );
            runtime.message(Message::Disconnect { connection });
            runtime.advance_workspace_launch();
            assert!(runtime.workspace_launch.is_none());
            empty(&runtime);
            assert_eq!(runtime.catalog.reserve_managed().unwrap(), 1);
        },
    );
}
