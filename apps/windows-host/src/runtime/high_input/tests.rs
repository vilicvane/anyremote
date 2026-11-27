use super::*;

fn route(id: u64, attachment: u64) -> Request {
    Request {
        connection: 17,
        request: InputRequest {
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            id: RequestId::new(id).unwrap(),
            attachment,
            command: InputCommand::Button {
                epoch: 7,
                mapping_id: 5,
                point: [100, 100],
                button: anyremote_session::Button::Left,
                down: id % 2 == 1,
            },
        },
        claimed_lease: false,
        activity: true,
    }
}

fn partial_status(cleanup: Option<wire::Cleanup>) -> wire::Status {
    wire::Status {
        run: wire::RunPhase::Allowed,
        binding: Some(wire::BindingStatus {
            binding_id: 3,
            attempt: wire::BindAttempt {
                authority_generation: 1,
                attempt_id: 9,
            },
            parent_display: wire::ParentDisplayStamp {
                display_id: 4,
                topology_revision: 1,
            },
            monitor: wire::MonitorFacts {
                device_name: "display".into(),
                bounds: [0, 0, 800, 600],
                virtual_bounds: [0, 0, 800, 600],
                dpi: [96, 96],
                primary: true,
            },
            phase: if cleanup.is_some() {
                wire::BindingPhase::Releasing
            } else {
                wire::BindingPhase::Bound
            },
            input: wire::InputState {
                epoch: 7,
                synchronized: false,
                pressed: vec![wire::Key {
                    virtual_key: 65,
                    scan_code: 30,
                    extended: false,
                }],
                buttons: vec![wire::Button::Left],
            },
            cleanup,
        }),
    }
}

#[test]
fn partial_native_failure_preserves_actual_ownership_and_original_reply_route() {
    let completion = completed_input(
        wire::Outcome::Rejected {
            error: wire::Failure {
                kind: wire::FailureKind::Native,
                message: "repeat inserted 1 of 3".into(),
                hresult: None,
                partial_repeat: Some(wire::PartialRepeat {
                    requested: 3,
                    inserted: 1,
                }),
            },
        },
        partial_status(None),
    );
    assert!(completion.needs_release);
    assert_eq!(completion.sequence, None);
    let event = route(33, 90).terminal(
        completion.sequence,
        completion.outcome,
        completion.state,
        completion.cleanup,
    );
    event.validate().unwrap();
    let ServerEvent::InputResult {
        request_id,
        attachment,
        state: Some(state),
        cleanup,
        outcome,
        ..
    } = event
    else {
        panic!("terminal input result")
    };
    assert_eq!(request_id, RequestId::new(33).unwrap());
    assert_eq!(attachment, 90);
    assert_eq!(state.keyboard.pressed.len(), 1);
    assert_eq!(state.buttons, vec![anyremote_session::Button::Left]);
    assert!(cleanup.is_none());
    assert!(
        matches!(outcome, InputOutcome::Rejected { error } if error.message == "repeat inserted 1 of 3")
    );
}

#[test]
fn applied_input_with_pending_cleanup_never_fabricates_accepted_or_empty_state() {
    let pending = wire::Cleanup::Pending {
        error: wire::Failure::new(
            wire::FailureKind::CleanupPending,
            "native capture still owned",
        ),
    };
    let completion = completed_input(
        wire::Outcome::Accepted {
            value: wire::Value::Applied {
                keyboard_sequence: Some(12),
            },
        },
        partial_status(Some(pending)),
    );
    assert!(
        completion.needs_release,
        "existing helper cleanup must enter the public Releasing lease"
    );
    let event = route(34, 90).terminal(
        completion.sequence,
        completion.outcome,
        completion.state,
        completion.cleanup,
    );
    event.validate().unwrap();
    assert!(matches!(event, ServerEvent::InputResult { sequence: None,
        outcome: InputOutcome::Rejected { .. }, state: Some(ref state),
        cleanup: Some(CleanupResult::Pending { .. }), .. } if state.keyboard.pressed.len() == 1));
}

#[test]
fn unknown_operation_has_no_invented_post_state_or_cleanup_claim() {
    let event = route(35, 90).terminal(
        None,
        InputOutcome::Rejected {
            error: Runtime::failure(
                ErrorCode::InputRejected,
                "delivery uncertain; may have applied",
            ),
        },
        None,
        None,
    );
    event.validate().unwrap();
    assert!(
        matches!(event, ServerEvent::InputResult { request_id, attachment: 90,
        sequence: None, state: None, cleanup: None, .. } if request_id == RequestId::new(35).unwrap())
    );
}

#[test]
fn bounded_queue_returns_overflow_request_and_preserves_each_down_and_up() {
    let mut queue = PendingRequests::default();
    for id in 1..=QUEUE_CAPACITY as u64 {
        assert!(queue.push(route(id, 90)).is_ok());
    }
    let overflow = queue.push(route(65, 90)).expect_err("queue bound enforced");
    assert_eq!(overflow.request.id, RequestId::new(65).unwrap());
    for id in 1..=QUEUE_CAPACITY as u64 {
        let item = queue.pop_front().unwrap();
        assert_eq!(item.request.id, RequestId::new(id).unwrap());
        assert!(
            matches!(item.request.command, InputCommand::Button { down, .. } if down == (id % 2 == 1))
        );
    }
    assert!(queue.pop_front().is_none());
}

#[test]
fn retiring_queue_keeps_original_requests_without_retargeting_or_dropping_an_up() {
    let mut queue = PendingRequests::default();
    for (id, attachment) in [(1, 90), (2, 91), (3, 90), (4, 91)] {
        assert!(queue.push(route(id, attachment)).is_ok());
    }
    let retired = queue.retire(90);
    assert_eq!(
        retired.iter().map(|r| r.request.id).collect::<Vec<_>>(),
        vec![RequestId::new(1).unwrap(), RequestId::new(3).unwrap()]
    );
    for id in [2, 4] {
        let remaining = queue.pop_front().unwrap();
        assert_eq!(remaining.request.id, RequestId::new(id).unwrap());
        assert_eq!(remaining.request.attachment, 91);
        assert!(matches!(
            remaining.request.command,
            InputCommand::Button { down: false, .. }
        ));
    }
    assert!(queue.is_empty());
    assert!(queue.retire(90).is_empty());
}
