use super::*;
use anyremote_session::TextCommand;

fn text(scope: &Scope, id: u64, epoch: u64, command: TextCommand) -> InputRequest {
    let mut request = motion(scope, id);
    request.observe_root_drag = None;
    request.command = InputCommand::Text { epoch, command };
    request
}

fn text_failure(events: &mut mpsc::Receiver<Outbound>, id: u64) -> anyremote_text::FailureKind {
    let Ok(Outbound::Input(ServerEvent::TextResult {
        request_id,
        outcome: Err(failure),
        ..
    })) = events.try_recv()
    else {
        panic!("expected a text failure for {id}");
    };
    assert_eq!(request_id.get(), id);
    failure.kind
}

#[test]
fn pending_move_then_text_then_up_use_wire_order_and_independent_text_authority() {
    for command in [
        TextCommand::Open { window_id: 7 },
        TextCommand::Snapshot { generation: 3 },
        TextCommand::Apply {
            generation: 3,
            operation: anyremote_text::Operation::Begin {
                context: 2,
                composition: 1,
            },
        },
    ] {
        with_pending(move |runtime, target, scope, events| {
            let epoch = scope.input.keyboard.epoch;
            let deadline = runtime.held_move_deadline();
            runtime.input(scope.connection(), &text(scope, 101, epoch, command));
            queue_up(runtime, target, scope);
            assert!(events.try_recv().is_err());
            assert_eq!(runtime.held_move_deadline(), deadline);
            next_seal(runtime, target);
            // Publishing the native state marker can notify directory
            // subscribers before the deferred input is dispatched.
            while let Ok(event) = events.try_recv() {
                match event {
                    Outbound::Control(event) => {
                        assert!(
                            matches!(
                                event,
                                ServerEvent::WindowChanged { .. }
                                    | ServerEvent::WindowOpened { .. }
                            ),
                            "unexpected control notification: {event:?}"
                        );
                    }
                    Outbound::Input(event) => panic!("input completed before its turn: {event:?}"),
                }
            }
            let mut sequence = Vec::new();
            runtime.advance_held_moves_with(
                |_| Some(scope.clone()),
                |rt, connection, req| {
                    sequence.push(req.id.get());
                    if matches!(req.command, InputCommand::Text { .. }) {
                        // The model owns the pointer but has no real text attachment.
                        // Production admission must issue the separate TSF rejection.
                        return rt.input_once(connection, req);
                    }
                    true
                },
            );
            assert_eq!(sequence, [100, 101, 200]);
            assert_eq!(
                text_failure(events, 101),
                anyremote_text::FailureKind::StaleContext
            );
            assert!(events.try_recv().is_err());
            assert!(runtime.hit_tests.drag.pending.is_none());
        });
    }
}

#[test]
fn text_cleanup_rechecks_its_own_generation_and_cannot_discard_held_motion() {
    with_pending(|runtime, target, scope, events| {
        let epoch = scope.input.keyboard.epoch;
        runtime.input(
            scope.connection(),
            &text(
                scope,
                101,
                epoch - 1,
                TextCommand::Snapshot { generation: 9 },
            ),
        );
        assert_eq!(text_failure(events, 101), anyremote_text::FailureKind::Busy);
        // With no earlier text operation, even an old-epoch Close goes directly
        // to the text handler. The modeled attachment has no real text lease.
        runtime.input(
            scope.connection(),
            &text(scope, 99, epoch - 1, TextCommand::Close { generation: 9 }),
        );
        assert_eq!(
            text_failure(events, 99),
            anyremote_text::FailureKind::StaleContext
        );
        runtime.input(
            scope.connection(),
            &text(scope, 102, epoch, TextCommand::Open { window_id: 7 }),
        );
        runtime.input(
            scope.connection(),
            &text(scope, 103, epoch, TextCommand::Snapshot { generation: 9 }),
        );
        assert_eq!(text_failure(events, 103), anyremote_text::FailureKind::Busy);
        // This Close must come after the earlier Open. It still gets a slot.
        runtime.input(
            scope.connection(),
            &text(scope, 104, epoch - 1, TextCommand::Close { generation: 9 }),
        );
        assert!(events.try_recv().is_err());
        for id in 105..105 + CAPACITY as u64 - 1 {
            runtime.input_with(
                scope.connection(),
                &motion(scope, id),
                |_| Some(scope.clone()),
                |_, _, _| panic!("MOVE overtook prior text"),
            );
        }
        queue_up(runtime, target, scope);
        let pending = runtime.hit_tests.drag.pending.as_ref().unwrap();
        assert_eq!(pending.requests.len(), CAPACITY + 3);
        assert_eq!(pending.requests[1].request.id.get(), 102);
        assert_eq!(pending.requests[2].request.id.get(), 104);
        assert!(pending.has_release());
        // Cancellation completes the independently queued text request once;
        // the pointer's UP and MOVEs remain unsubmitted.
        runtime.cancel_held_moves(None, None, "lease revoked");
        assert!(
            matches!(events.try_recv(), Ok(Outbound::Input(ServerEvent::InputResult { request_id, outcome: InputOutcome::Rejected { .. }, .. })) if request_id.get() == 100)
        );
        assert_eq!(text_failure(events, 102), anyremote_text::FailureKind::Busy);
        assert_eq!(text_failure(events, 104), anyremote_text::FailureKind::Busy);
        assert_eq!(replies(events).len(), CAPACITY);
        assert!(events.try_recv().is_err());
    });
}
