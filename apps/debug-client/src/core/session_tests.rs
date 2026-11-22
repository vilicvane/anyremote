use super::*;
use anyremote_session::{
    ActivationOutcome, AppState, InputSnapshot, KeyboardState, WindowsSessionState,
};

pub(super) fn allowed(generation: u64, revision: u64) -> WindowsSessionInfo {
    WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: "ab".repeat(32),
        generation,
        revision,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    }
}

fn changed(core: &mut ClientCore, status: WindowsSessionInfo) {
    core.server(
        ServerEvent::WindowsSessionChanged { status },
        Instant::now(),
    )
    .unwrap();
}


#[test]
fn takeover_blocks_late_activation_and_reset_ack_and_clears_pending_gesture() {
    let mut core = tests::active();
    let now = Instant::now();
    core.activate(9, 1, now).unwrap();
    let activation = RequestId::new(core.wire).unwrap();
    core.take_effects();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::Returning;
    changed(&mut core, local);
    core.server(
        ServerEvent::Activation {
            request_id: activation,
            attachment: 10,
            outcome: ActivationOutcome::Foreground,
            window: crate::test_support::window(true, 3),
        },
        now,
    )
    .unwrap();
    assert!(!core.input.arming());
    assert!(core.reset_input(10, now).is_err());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );

    changed(&mut core, allowed(2, 3));
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    let (request_id, sequence, epoch) = tests::reset(&mut core);
    let mut local = allowed(2, 4);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local);
    core.server(
        ServerEvent::InputResult {
            request_id,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Accepted,
            state: Some(InputSnapshot {
                keyboard: KeyboardState {
                    epoch,
                    synchronized: true,
                    pressed: vec![],
                },
                buttons: vec![],
            }),
            cleanup: None,
        },
        now,
    )
    .unwrap();
    assert!(!core.input.synchronized());
    assert!(core.resume_after_cleanup.is_none());
}

#[test]
fn authority_is_confirmed_on_reconnect_and_old_generation_never_reclaims() {
    let mut core = tests::active();
    let mut local = allowed(1, 2);
    local.state = WindowsSessionState::LocalOnly;
    changed(&mut core, local.clone());
    changed(&mut core, allowed(1, 1));
    changed(&mut core, allowed(1, 3));
    assert_eq!(core.windows_session(), Some(&local));
    assert!(!core.remote_allowed());
    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    assert!(!core.remote_allowed());
    core.server(ServerEvent::InputDesktopChanged {revision:1,state:anyremote_session::InputDesktopState::DefaultActive},Instant::now()).unwrap();
    assert!(!core.remote_allowed());
    core.server(ServerEvent::InputDesktopReady {revision:2},Instant::now()).unwrap();
    assert!(!core.remote_allowed());
    core.server(ServerEvent::InputDesktopReady {revision:1},Instant::now()).unwrap();
    assert!(core.remote_allowed());
    assert!(!core.input.synchronized());
    assert!(!core.input.arming());

    core.on_disconnected("test").unwrap();
    core.connection = Connection::Connected;
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(2, 4));
    core.server(ServerEvent::InputDesktopChanged {revision:1,state:anyremote_session::InputDesktopState::DefaultActive},Instant::now()).unwrap();
    assert!(!core.remote_allowed());
    core.server(ServerEvent::InputDesktopReady {revision:1},Instant::now()).unwrap();
    assert!(core.remote_allowed());
}

#[test]
fn pending_return_immediately_blocks_input_and_old_status_cannot_reenable_it() {
    let mut core = tests::active();
    core.return_local(7, 1, Instant::now()).unwrap();
    let request_id = RequestId::new(core.wire).unwrap();
    assert!(!core.remote_allowed());
    changed(&mut core, allowed(1, 1));
    assert!(!core.remote_allowed());
    assert!(core.activate(8, 1, Instant::now()).is_err());
    let mut status = allowed(1, 2);
    status.state = WindowsSessionState::Returning;
    core.server(
        ServerEvent::LocalReturnRequested { request_id, status },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.remote_allowed());
    assert!(!core.input.arming());
}

#[test]
fn last_window_closed_does_not_remove_the_running_app() {
    let mut core = tests::active();
    let app = AppInfo {
        app_id: 1,
        launcher_id: Some("fixture".into()),
        label: "Fixture".into(),
        process_id: Some(123),
        state: AppState::Running,
    };
    core.server(ServerEvent::AppChanged { app: app.clone() }, Instant::now())
        .unwrap();
    core.server(ServerEvent::AppClosed { app_id: 1 }, Instant::now())
        .unwrap();
    assert_eq!(core.apps, [app]);
    assert!(core.windows.is_empty());
    core.server(
        ServerEvent::AppExited {
            app_id: 1,
            exit_code: Some(0),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.apps.is_empty());
}

#[test]
fn unknown_session_cannot_launch_attach_or_send_input() {
    let mut core = ClientCore::new(None);
    core.connection = Connection::Connected;
    let now = Instant::now();
    assert!(
        core.control(
            1,
            Command::LaunchApp {
                launcher_id: "fixture".into()
            },
            now
        )
        .is_err()
    );
    assert!(core.select(2, Some(20), now).is_err());
    assert!(core.reset_input(3, now).is_err());
    core.control(4, Command::ListApps, now).unwrap();
    core.control(5, Command::WindowsSessionStatus, now).unwrap();
    assert_eq!(core.pending_count(), 2);
}
