use super::*;

fn keyboard(events: Vec<KeyboardEvent>) -> InputOp {
    InputOp::Keyboard {
        sequence: 1,
        events,
    }
}

#[test]
fn rejects_unknown_fields_and_variants_before_execution() {
    for json in [
        r#"{"type":"shutdown","extra":true}"#,
        r#"{"type":"input_inject","count":1}"#,
        r#"{"type":"operation","op_id":1,"command":{"type":"release","binding_id":2,"mode":"keep_binding","extra":true}}"#,
        r#"{"type":"revoke","scope":{"type":"run","binding_id":2},"reason":"host_stopping"}"#,
    ] {
        assert!(serde_json::from_str::<HostFrame>(json).is_err(), "{json}");
    }
    assert!(
        serde_json::from_str::<Cleanup>(r#"{"type":"complete","error":"still held"}"#).is_err()
    );
    assert!(serde_json::from_str::<Value>(r#"{"type":"release_started","binding_id":2}"#).is_err());
}

#[test]
fn validates_entire_keyboard_batch_before_native_conversion() {
    let valid = KeyboardEvent::Key {
        epoch: 1,
        key: Key {
            virtual_key: 0xa0,
            scan_code: 0x2a,
            extended: false,
        },
        down: true,
        repeat: false,
        repeat_count: 1,
        system: true,
    };
    assert!(keyboard(vec![valid.clone(); MAX_KEYS]).validate().is_ok());
    assert!(
        keyboard(vec![valid.clone(); MAX_KEYS + 1])
            .validate()
            .is_err()
    );
    assert!(
        keyboard(vec![valid.clone(), KeyboardEvent::Reset { epoch: 2 }])
            .validate()
            .is_err()
    );
    let mut invalid = valid.clone();
    if let KeyboardEvent::Key { key, .. } = &mut invalid {
        key.scan_code = 256;
    }
    assert!(keyboard(vec![valid.clone(), invalid]).validate().is_err());
    let native = anyremote_input::KeyboardEvent::from(&valid);
    assert_eq!(KeyboardEvent::from(&native), valid);
}

#[test]
fn physical_bounds_and_unsigned_generation_survive_round_trip() {
    let request = BindRequest {
        attempt: BindAttempt {
            authority_generation: u64::MAX,
            attempt_id: 2,
        },
        parent_display: ParentDisplayStamp {
            display_id: 3,
            topology_revision: 4,
        },
        monitor: MonitorFacts {
            device_name: "\\\\.\\DISPLAY2".into(),
            bounds: [-1920, -100, 0, 980],
            virtual_bounds: [-1920, -100, 1920, 1080],
            dpi: [144, 144],
            primary: false,
        },
    };
    let frame = HostFrame::Operation {
        op_id: 1,
        command: Mutation::Bind(request),
    };
    let encoded = serde_json::to_vec(&frame).unwrap();
    let decoded: HostFrame = serde_json::from_slice(&encoded).unwrap();
    decoded.validate().unwrap();
    assert_eq!(frame, decoded);
    let HostFrame::Operation {
        command: Mutation::Bind(mut request),
        ..
    } = decoded
    else {
        panic!()
    };
    request.monitor.virtual_bounds[0] = -1900;
    assert!(request.validate().is_err());
}

#[test]
fn diagnostics_truncate_only_on_utf8_boundaries() {
    let error = Failure::new(FailureKind::Native, "原".repeat(MAX_DIAGNOSTIC_BYTES));
    assert!(error.message.len() <= MAX_DIAGNOSTIC_BYTES);
    assert!(error.message.ends_with('原'));
    error.validate().unwrap();
}

#[test]
fn stopped_does_not_prove_a_live_or_unknown_binding_clean() {
    let status = Status {
        run: RunPhase::Allowed,
        binding: None,
    };
    assert!(
        HelperFrame {
            notice_seq: 1,
            notice: Notice::Stopped { status }
        }
        .validate()
        .is_err()
    );
    let status = Status {
        run: RunPhase::Revoked,
        binding: None,
    };
    HelperFrame {
        notice_seq: 1,
        notice: Notice::Stopped { status },
    }
    .validate()
    .unwrap();
}

#[test]
fn complete_cleanup_cannot_hide_a_pressed_key_or_live_binding() {
    let binding = BindingStatus {
        binding_id: 1,
        attempt: BindAttempt {
            authority_generation: 1,
            attempt_id: 1,
        },
        parent_display: ParentDisplayStamp {
            display_id: 1,
            topology_revision: 1,
        },
        monitor: MonitorFacts {
            device_name: "display".into(),
            bounds: [0, 0, 1920, 1080],
            virtual_bounds: [0, 0, 1920, 1080],
            dpi: [96, 96],
            primary: true,
        },
        phase: BindingPhase::Retired,
        input: InputState {
            epoch: 1,
            synchronized: false,
            pressed: vec![Key {
                virtual_key: 0xa0,
                scan_code: 0x2a,
                extended: false,
            }],
            buttons: vec![],
        },
        cleanup: Some(Cleanup::Complete {}),
    };
    let mut status = Status {
        run: RunPhase::Revoked,
        binding: Some(binding),
    };
    assert!(status.validate().is_err());
    status.binding.as_mut().unwrap().input.pressed.clear();
    status.validate().unwrap();
    status.binding.as_mut().unwrap().phase = BindingPhase::Bound;
    assert!(
        HelperFrame {
            notice_seq: 3,
            notice: Notice::Stopped { status }
        }
        .validate()
        .is_err()
    );
}
