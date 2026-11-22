use super::*;
use anyremote_session::{WindowMode, WindowModeAction};

fn change(
    host: &mut Runtime,
    connection: u64,
    attachment: u64,
    id: u64,
    generation: u64,
    action: WindowModeAction,
) {
    host.message(Message::Control {
        connection,
        request: ControlRequest {
            id: RequestId::new(id).unwrap(),
            command: Command::SetWindowMode {
                attachment,
                generation,
                action,
            },
        },
    });
}

#[test]
fn invalid_mode_requests_leave_the_selected_window_and_lease_untouched() {
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::invalid_mode_requests_leave_the_selected_window_and_lease_untouched"
    )) {
        return;
    }
    let _apartment = native::Apartment::new().unwrap();
    let window = OwnedWindow::new(false);
    let (mut host, mut events, connection, attachment, before) = window_runtime(&window);
    // These admission checks must reject before catalog discovery. The input
    // controller lives on the ordinary desktop, whose unrelated windows may
    // legitimately keep changing throughout the test.
    drain(&mut events);
    let hidden = host
        .mode_target(connection, attachment)
        .err()
        .expect("hidden root admitted");
    assert!(
        hidden.to_string().contains("hidden or disabled"),
        "{hidden:#}"
    );
    change(
        &mut host,
        connection,
        attachment + 1,
        111,
        1,
        WindowModeAction::Minimize,
    );
    change(
        &mut host,
        connection,
        attachment,
        112,
        0,
        WindowModeAction::Restore,
    );
    host.desktop_ready_revision = None;
    change(
        &mut host,
        connection,
        attachment,
        114,
        1,
        WindowModeAction::ShowNormal,
    );
    let errors: Vec<_> = drain(&mut events)
        .into_iter()
        .filter_map(|event| match event {
            ServerEvent::Error {
                request_id,
                attachment: Some(view),
                error,
            } => Some((request_id.get(), view, error.code)),
            ServerEvent::WindowModeResult { .. } => {
                panic!("rejected action produced a mode result")
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        errors,
        [
            (111, attachment + 1, ErrorCode::InvalidRequest),
            (112, attachment, ErrorCode::InvalidRequest),
            (114, attachment, ErrorCode::SessionUnavailable),
        ]
    );
    assert!(!host.viewport.busy() && !host.viewport.manages_placement());
    assert_eq!(host.state.snapshot().lease, LeaseState::Available);
    let after = host.tracker.track(window.0).unwrap().snapshot().unwrap();
    assert_eq!(
        (after.window, after.minimized),
        (before.window, before.minimized)
    );
}

#[test]
#[ignore = "visible HWND on the ordinary input desktop; dedicated Windows lab VM only"]
fn minimize_without_video_rejects_replay_and_detach_restores_the_original_window() {
    require_native_lab();
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::minimize_without_video_rejects_replay_and_detach_restores_the_original_window"
    )) {
        return;
    }
    let _apartment = native::Apartment::new().unwrap();
    let _dpi = native::PhysicalPixels::new().unwrap();
    let window = OwnedWindow::new(true);
    let (mut host, mut events, connection, attachment, before) = window_runtime(&window);
    host.authority = Authority::new(None).unwrap();
    host.observe_authority().unwrap();
    observe_fixture(&mut host);
    drain(&mut events);
    host.state.claim_control(connection, attachment).unwrap();
    change(
        &mut host,
        connection,
        attachment,
        120,
        9,
        WindowModeAction::Minimize,
    );
    let limit = Instant::now() + Duration::from_secs(5);
    let result = loop {
        pump_fixture_messages();
        host.advance_window_mode();
        let replies = drain(&mut events);
        if let Some(reply) = replies.into_iter().find(|event| {
            matches!(
                event,
                ServerEvent::WindowModeResult { .. } | ServerEvent::Error { .. }
            )
        }) {
            break reply;
        }
        assert!(Instant::now() < limit, "mode request produced no reply");
        std::thread::yield_now();
    };
    assert!(
        matches!(&result, ServerEvent::WindowModeResult { request_id, attachment: view, generation: 9, mode: WindowMode::Minimized }
        if request_id.get() == 120 && *view == attachment),
        "{result:?}"
    );
    assert_eq!(host.state.snapshot().lease, LeaseState::Available);
    let view = host.active.as_ref().unwrap().view.window().unwrap();
    assert!(view.target.snapshot().unwrap().minimized);
    assert!(!view.stream.capture_ready());
    assert_eq!(view.stream.last_mapping_id(), 0);
    observe_fixture(&mut host);
    change(
        &mut host,
        connection,
        attachment,
        121,
        9,
        WindowModeAction::Restore,
    );
    assert!(drain(&mut events).iter().any(|e| matches!(e,
        ServerEvent::Error { request_id, error, .. } if request_id.get() == 121 && error.message.contains("generation"))));
    host.retire(connection, attachment).unwrap();
    assert_restored(&mut host, &before);
}
