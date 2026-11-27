use anyremote_session::{
    CleanupResult, InputCommand, InputRequest, RequestId, ServerEvent, TextCommand, TextGeometry,
};
use anyremote_text::{Context, Failure, FailureKind, Operation, Reply, Surrounding};

fn input(command: TextCommand) -> InputRequest {
    InputRequest {
        gesture: None,
        observe_root_drag: None,
        observe_root_resize: false,
        id: RequestId::new(1).unwrap(),
        attachment: 2,
        command: InputCommand::Text { epoch: 3, command },
    }
}

#[test]
fn desktop_text_requires_an_explicit_capability_and_a_presented_target() {
    let legacy = serde_json::json!({"Welcome":{"version":4,"session_id":1,"connection_id":2,
        "clipboard_exchange":false,"app_audio":false,"microphone":false}});
    let event: ServerEvent = serde_json::from_value(legacy).unwrap();
    assert!(matches!(
        event,
        ServerEvent::Welcome {
            desktop_text: false,
            ..
        }
    ));
    assert!(
        serde_json::to_value(event).unwrap()["Welcome"]
            .get("desktop_text")
            .is_none()
    );
    for (window_id, mapping_id, input_revision) in [(0, 1, 1), (1, 0, 1), (1, 1, 0), (8, 41, 2)] {
        let request = input(TextCommand::OpenDesktop {
            window_id,
            mapping_id,
            input_revision,
        });
        assert_eq!(
            request.validate().is_ok(),
            window_id != 0 && mapping_id != 0 && input_revision != 0
        );
    }
}

#[test]
fn text_requests_require_outer_generations_and_do_not_expose_unscoped_abort() {
    input(TextCommand::Open { window_id: 4 })
        .validate()
        .unwrap();
    input(TextCommand::Snapshot { generation: 5 })
        .validate()
        .unwrap();
    input(TextCommand::Close { generation: 5 })
        .validate()
        .unwrap();
    assert!(
        input(TextCommand::Close { generation: 0 })
            .validate()
            .is_err()
    );
    for operation in [Operation::Snapshot, Operation::Abort { composition: 1 }] {
        assert!(
            input(TextCommand::Apply {
                generation: 5,
                operation
            })
            .validate()
            .is_err()
        );
    }
    let request = input(TextCommand::Apply {
        generation: 5,
        operation: Operation::Insert {
            context: 1,
            transaction: 1,
            text: "你好😀".encode_utf16().collect(),
        },
    });
    request.validate().unwrap();
    let decoded: InputRequest =
        serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    assert_eq!(decoded, request);
    assert!(
        !request
            .command
            .diagnostic()
            .to_string()
            .contains("\"text\"")
    );
}

#[test]
fn text_replies_have_typed_failure_and_independent_correlation() {
    let mut event = ServerEvent::TextResult {
        request_id: RequestId::new(7).unwrap(),
        attachment: 2,
        generation: Some(5),
        outcome: Ok(Reply::rejected(
            Failure::new(FailureKind::OutcomeUnknown, "deadline"),
            Context {
                composition: Some(9),
                ..Default::default()
            },
        )),
        cleanup: None,
    };
    event.validate().unwrap();
    assert_eq!(event.request_id().unwrap().get(), 7);
    let ServerEvent::TextResult { cleanup, .. } = &mut event else {
        unreachable!()
    };
    *cleanup = Some(CleanupResult::Complete);
    assert!(event.validate().is_err());
    let ServerEvent::TextResult {
        generation,
        cleanup,
        outcome,
        ..
    } = &mut event
    else {
        unreachable!()
    };
    *generation = None;
    *cleanup = None;
    *outcome = Err(Failure::new(
        FailureKind::StaleContext,
        "retired generation",
    ));
    event.validate().unwrap();
}

#[test]
fn native_text_geometry_does_not_claim_a_video_capture_origin_and_logs_redact_text() {
    let event = ServerEvent::TextContext {
        attachment: 2,
        generation: 5,
        window_id: 4,
        geometry: TextGeometry {
            position_revision: 1,
            layout_revision: 2,
            input_revision: 3,
            window: [-500, 0, 100, 400],
            client: [-492, 30, 92, 392],
            dpi: 144,
        },
        context: Context {
            epoch: 1,
            hwnd: 10,
            supported: true,
            caret: Some([-480, 40, -479, 60]),
            surrounding: Some(Surrounding {
                text: "private".encode_utf16().collect(),
                selection: [0, 0],
                composition: None,
            }),
            ..Default::default()
        },
    };
    event.validate().unwrap();
    assert!(event.request_id().is_none());
    let diagnostic = event.diagnostic().to_string();
    assert!(!diagnostic.contains("capture_origin"));
    assert!(!diagnostic.contains("\"text\""));
    assert!(diagnostic.contains("utf16_units"));
    let wire: ServerEvent = serde_json::from_slice(&serde_json::to_vec(&event).unwrap()).unwrap();
    assert_eq!(wire, event);
}
