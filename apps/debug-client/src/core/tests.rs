use super::*;
use crate::{
    frame_queue::FrameQueue,
    test_support::{header, window},
};
use anyremote_session::{ErrorCode, Failure, InputSnapshot, KeyboardState, media::VideoFrame};

fn id(n: u64) -> RequestId {
    RequestId::new(n).unwrap()
}
fn error() -> Failure {
    Failure {
        code: ErrorCode::InputRejected,
        message: "fixture rejection".into(),
    }
}
fn active() -> ClientCore {
    let mut core = ClientCore::new(None);
    core.connection = Connection::Connected;
    core.attachment = Some(Attachment {
        id: 10,
        connection_id: 1,
        window_id: 20,
    });
    core.windows.push(window(true, 1));
    core
}
fn state(epoch: u64, synchronized: bool) -> InputSnapshot {
    InputSnapshot {
        keyboard: KeyboardState {
            epoch,
            synchronized,
            pressed: vec![],
        },
        buttons: vec![],
    }
}
fn reset(core: &mut ClientCore) -> (RequestId, u64, u64) {
    core.reset_input(1, Instant::now()).unwrap();
    let input = core
        .take_effects()
        .into_iter()
        .find_map(|e| {
            if let Effect::Input(r) = e {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    let InputCommand::Keyboard { sequence, .. } = input.command else {
        panic!()
    };
    (input.id, sequence, core.input.epoch())
}

#[test]
fn rejected_release_is_terminal_and_never_retries_itself() {
    let mut core = active();
    core.release(Instant::now()).unwrap();
    let request = core
        .take_effects()
        .into_iter()
        .find_map(|e| {
            if let Effect::Input(r) = e {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    core.server(
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: 10,
            sequence: None,
            outcome: InputOutcome::Rejected { error: error() },
            state: None,
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    assert_eq!(core.pending_count(), 0);
}

#[test]
fn rejection_without_cleanup_requests_one_release_but_pending_does_not() {
    for cleanup in [
        None,
        Some(CleanupResult::Pending { error: error() }),
        Some(CleanupResult::Complete),
    ] {
        let mut core = active();
        let (request, sequence, epoch) = reset(&mut core);
        core.server(
            ServerEvent::InputResult {
                request_id: request,
                attachment: 10,
                sequence: Some(sequence),
                outcome: InputOutcome::Rejected { error: error() },
                state: Some(state(epoch, false)),
                cleanup: cleanup.clone(),
            },
            Instant::now(),
        )
        .unwrap();
        let releases = core
            .take_effects()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Effect::Input(InputRequest {
                        command: InputCommand::Release,
                        ..
                    })
                )
            })
            .count();
        assert_eq!(releases, usize::from(cleanup.is_none()));
        assert!(!core.input.synchronized());
    }
}

#[test]
fn old_input_reply_push_and_old_attachment_cannot_invalidate_new_epoch() {
    let mut core = active();
    let (old, sequence, epoch) = reset(&mut core);
    let (new, new_sequence, new_epoch) = reset(&mut core);
    core.server(
        ServerEvent::InputResult {
            request_id: old,
            attachment: 10,
            sequence: Some(sequence),
            outcome: InputOutcome::Rejected { error: error() },
            state: Some(state(epoch, false)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.server(
        ServerEvent::InputState {
            attachment: 10,
            state: state(epoch, false),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    core.server(
        ServerEvent::InputState {
            attachment: 9,
            state: state(new_epoch, false),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert_eq!(core.input.epoch(), new_epoch);
    assert!(!core.input.synchronized());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    core.server(
        ServerEvent::InputResult {
            request_id: new,
            attachment: 10,
            sequence: Some(new_sequence),
            outcome: InputOutcome::Accepted,
            state: Some(state(new_epoch, true)),
            cleanup: None,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.input.synchronized());
}

#[test]
fn pending_detach_retires_view_without_attaching_latest_selection() {
    let mut core = active();
    core.select(1, Some(30), Instant::now()).unwrap();
    let wire = core.wire;
    core.select(2, Some(40), Instant::now()).unwrap();
    core.take_effects();
    core.server(
        ServerEvent::Detached {
            request_id: id(wire),
            attachment: 10,
            cleanup: CleanupResult::Pending { error: error() },
        },
        Instant::now(),
    )
    .unwrap();
    assert!(core.attachment.is_none());
    assert!(!core.switching.busy());
    assert!(!core.take_effects().iter().any(|e| matches!(
        e,
        Effect::Control(ControlRequest {
            command: Command::Attach { .. },
            ..
        })
    )));
}

#[test]
fn late_detached_for_old_attachment_does_not_cancel_new_selection() {
    let mut core = active();
    core.select(1, Some(40), Instant::now()).unwrap();
    let wire = core.wire;
    core.server(
        ServerEvent::Detached {
            request_id: id(wire + 100),
            attachment: 9,
            cleanup: CleanupResult::Complete,
        },
        Instant::now(),
    )
    .unwrap();
    assert_eq!(core.attachment.as_ref().unwrap().id, 10);
    assert_eq!(core.switching.desired().unwrap().window, Some(40));
}

#[test]
fn first_idr_before_attached_survives_clear_effect_before_presentation() {
    let mut core = ClientCore::new(None);
    core.connection = Connection::Connected;
    core.select(1, Some(20), Instant::now()).unwrap();
    let wire = core.wire;
    // Apply effects from the selection before the network has sent first media.
    core.take_effects();
    let mut frames = FrameQueue::new();
    frames.push(VideoFrame {
        header: header(1, 1),
        h264: vec![],
        alpha: None,
    });
    core.server(
        ServerEvent::Attached {
            request_id: id(wire),
            attachment: Attachment {
                id: 10,
                connection_id: 1,
                window_id: 20,
            },
            window: window(true, 1),
        },
        Instant::now(),
    )
    .unwrap();
    let mut cleared = false;
    for effect in core.take_effects() {
        match effect {
            Effect::ClearVideo { queue } => {
                assert!(!queue);
                cleared = true;
                if queue {
                    frames.clear();
                }
            }
            Effect::SelectWindow(_) => assert!(
                cleared,
                "retire old display before synchronizing the selected row"
            ),
            _ => {}
        }
    }
    assert!(cleared);
    // The adapter presents only after it has drained these effects.
    assert_eq!(
        frames.pop().unwrap().frame.header.attachment,
        core.attachment.unwrap().id
    );
}

#[test]
fn activation_after_switch_and_disconnect_does_not_restore_input() {
    let mut core = active();
    core.activate(1, 1, Instant::now()).unwrap();
    let wire = core.wire;
    core.select(2, Some(30), Instant::now()).unwrap();
    core.take_effects();
    core.server(
        ServerEvent::Activation {
            request_id: id(wire),
            attachment: 10,
            outcome: anyremote_session::ActivationOutcome::Foreground,
            window: window(true, 7),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.input.arming());
    assert!(
        !core
            .take_effects()
            .iter()
            .any(|e| matches!(e, Effect::Input(_)))
    );
    core.disconnect(3).unwrap();
    core.server(
        ServerEvent::Activation {
            request_id: id(wire),
            attachment: 10,
            outcome: anyremote_session::ActivationOutcome::Foreground,
            window: window(true, 7),
        },
        Instant::now(),
    )
    .unwrap();
    assert!(!core.input.arming());
}

#[test]
fn core_rejects_malformed_server_event_without_mutating_state() {
    let mut core = active();
    let epoch = core.input.epoch();
    assert!(
        core.server(
            ServerEvent::InputResult {
                request_id: id(1),
                attachment: 10,
                sequence: None,
                outcome: InputOutcome::Accepted,
                state: None,
                cleanup: None
            },
            Instant::now()
        )
        .is_err()
    );
    assert_eq!(core.input.epoch(), epoch);
}
