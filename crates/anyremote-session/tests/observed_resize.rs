use anyremote_session::{
    ErrorCode, Failure, Geometry, InputCommand, InputOutcome, InputRequest, RequestId, ServerEvent,
    media::ViewMapping,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};

fn down() -> Value {
    json!({"id":5,"attachment":7,"observe_root_drag":2,"observe_root_resize":true,
        "command":{"Button":{"epoch":1,"mapping_id":1,"point":[4,5],"button":"Left","down":true}}})
}

fn mapping() -> Value {
    let geometry = json!({"position_revision":1,"layout_revision":2,"input_revision":3,
        "window":[0,0,40,30],"client":[1,2,39,29],"capture_origin":[0,0]});
    json!({"Mapping":{"attachment":7,"mapping_id":4,"size":[40,30],
        "mapping":{"Window":{"window_id":3,"geometry":geometry,"surfaces":[
            {"window_id":3,"geometry":geometry,"enabled":true,"foreground":true,"capture_timestamp_100ns":1}]}}}})
}

// Exact pre-extension shapes; the command and media types are unchanged. An
// older reader ignores these optional fields, rather than gaining a resize
// observation or interpreting a resize as a translation.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct PreviousInput {
    id: RequestId,
    attachment: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observe_root_drag: Option<RequestId>,
    command: InputCommand,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum PreviousEvent {
    Mapping {
        attachment: u64,
        mapping_id: u64,
        mapping: ViewMapping,
        size: [u32; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_drag: Option<RequestId>,
    },
}

#[test]
fn old_senders_and_readers_keep_the_existing_wire_shape() {
    let mut old_input = down();
    old_input
        .as_object_mut()
        .unwrap()
        .remove("observe_root_resize");
    old_input
        .as_object_mut()
        .unwrap()
        .remove("observe_root_drag");
    let current: InputRequest = from_value(old_input.clone()).unwrap();
    current.validate().unwrap();
    assert!(!current.observe_root_resize);
    assert_eq!(to_value(current).unwrap(), old_input);
    let old_mapping = mapping();
    let current: ServerEvent = from_value(old_mapping.clone()).unwrap();
    current.validate().unwrap();
    assert_eq!(to_value(current).unwrap(), old_mapping);

    let previous: PreviousInput = from_value(down()).unwrap();
    let mut expected = down();
    expected
        .as_object_mut()
        .unwrap()
        .remove("observe_root_resize");
    assert_eq!(to_value(previous).unwrap(), expected);
    let mut tagged = mapping();
    tagged["Mapping"]["root_resize"] = json!(2);
    let previous: PreviousEvent = from_value(tagged).unwrap();
    assert_eq!(to_value(previous).unwrap(), old_mapping);
}

#[test]
fn resize_opt_in_is_only_on_the_original_left_down() {
    let mut begin = down();
    begin["command"] = json!({"BeginClick":{"sequence":1,"epoch":1,"mapping_id":1,
        "point":[4,5],"button":"Left"}});
    for value in [down(), begin] {
        let request: InputRequest = from_value(value.clone()).unwrap();
        request.validate().unwrap();
        assert_eq!(to_value(request).unwrap(), value);
    }
    let mut motion = down();
    motion["command"] = json!({"PointerMove":{"epoch":1,"mapping_id":4,"point":[5,6]}});
    assert!(
        from_value::<InputRequest>(motion.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    motion
        .as_object_mut()
        .unwrap()
        .remove("observe_root_resize");
    from_value::<InputRequest>(motion)
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn invalid_resize_opt_in_keeps_request_and_attachment_for_the_terminal_error() {
    let mut missing = down();
    missing.as_object_mut().unwrap().remove("observe_root_drag");
    let mut future = down();
    future["observe_root_drag"] = json!(5);
    let mut cases = vec![missing, future];
    for command in [
        json!({"Button":{"epoch":1,"mapping_id":1,"point":[4,5],"button":"Left","down":false}}),
        json!({"Button":{"epoch":1,"mapping_id":1,"point":[4,5],"button":"Right","down":true}}),
        json!({"BeginClick":{"sequence":1,"epoch":1,"mapping_id":1,"point":[4,5],"button":"Right"}}),
        json!({"PointerMove":{"epoch":1,"mapping_id":1,"point":[4,5]}}),
        json!({"Wheel":{"epoch":1,"mapping_id":1,"point":[4,5],"delta":120,"horizontal":false}}),
        json!({"Keyboard":{"sequence":1,"events":[{"KeyboardReset":{"epoch":1}}]}}),
        json!({"Text":{"epoch":1,"command":{"Open":{"window_id":3}}}}),
        json!("Release"),
    ] {
        let mut value = down();
        value["command"] = command;
        cases.push(value);
    }
    for value in cases {
        let request: InputRequest = from_value(value.clone()).unwrap();
        assert!(request.validate().is_err(), "{value}");
        assert_eq!(request.id, RequestId::new(5).unwrap());
        assert_eq!(request.attachment, 7);
        // Validation is non-consuming. A receiver can return the one terminal
        // input rejection using this exact request, without decoding a new ID.
        let reply = ServerEvent::InputResult {
            request_id: request.id,
            attachment: request.attachment,
            sequence: None,
            outcome: InputOutcome::Rejected {
                error: Failure {
                    code: ErrorCode::InvalidRequest,
                    message: "invalid observation".into(),
                },
            },
            state: None,
            cleanup: None,
        };
        reply.validate().unwrap();
        let decoded: ServerEvent = from_value(to_value(&reply).unwrap()).unwrap();
        assert_eq!(decoded, reply);
        assert_eq!(decoded.request_id(), Some(request.id));
    }
}

#[test]
fn resize_mapping_requires_one_enabled_foreground_window_root() {
    let mut valid = mapping();
    valid["Mapping"]["root_resize"] = json!(2);
    from_value::<ServerEvent>(valid.clone())
        .unwrap()
        .validate()
        .unwrap();
    let mut cases = Vec::new();
    let mut both = valid.clone();
    both["Mapping"]["root_drag"] = json!(2);
    cases.push(both);
    let mut desktop = valid.clone();
    desktop["Mapping"]["mapping"] =
        json!({"Desktop":{"display_id":9,"revision":1,"bounds":[0,0,40,30],"dpi":96}});
    cases.push(desktop);
    for field in ["enabled", "foreground"] {
        let mut inactive = valid.clone();
        inactive["Mapping"]["mapping"]["Window"]["surfaces"][0][field] = json!(false);
        cases.push(inactive);
    }
    let mut popup = valid.clone();
    let surfaces = popup["Mapping"]["mapping"]["Window"]["surfaces"]
        .as_array_mut()
        .unwrap();
    let mut child = surfaces[0].clone();
    child["window_id"] = json!(4);
    surfaces.insert(0, child);
    cases.push(popup);
    for value in cases {
        assert!(
            from_value::<ServerEvent>(value.clone())
                .unwrap()
                .validate()
                .is_err(),
            "{value}"
        );
    }
    // Ordinary desktop mappings remain valid when neither observation is set.
    let mut desktop = mapping();
    desktop["Mapping"]["mapping"] =
        json!({"Desktop":{"display_id":9,"revision":1,"bounds":[0,0,40,30],"dpi":96}});
    from_value::<ServerEvent>(desktop)
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn optional_resize_fields_reject_wrong_json_types_and_zero_correlations() {
    for bad in [Value::Null, json!(1), json!("true")] {
        let mut value = down();
        value["observe_root_resize"] = bad;
        assert!(from_value::<InputRequest>(value).is_err());
    }
    for field in ["id", "observe_root_drag"] {
        let mut value = down();
        value[field] = json!(0);
        assert!(from_value::<InputRequest>(value).is_err());
    }
    for bad in [json!(0), json!(-1), json!(true)] {
        let mut value = mapping();
        value["Mapping"]["root_resize"] = bad;
        assert!(from_value::<ServerEvent>(value).is_err());
    }
    let mut explicit_defaults = mapping();
    explicit_defaults["Mapping"]["root_resize"] = Value::Null;
    assert_eq!(
        to_value(from_value::<ServerEvent>(explicit_defaults).unwrap()).unwrap(),
        mapping()
    );
}

#[test]
fn original_root_drag_mapping_remains_compatible() {
    let mut value = mapping();
    value["Mapping"]["root_drag"] = json!(2);
    let current: ServerEvent = from_value(value.clone()).unwrap();
    current.validate().unwrap();
    let previous: PreviousEvent = from_value(value.clone()).unwrap();
    assert_eq!(to_value(previous).unwrap(), value);
    assert_eq!(to_value(current).unwrap(), value);
    // Keep the fixture honest: it describes the same physical root and canvas.
    let geometry: Geometry =
        from_value(value["Mapping"]["mapping"]["Window"]["geometry"].clone()).unwrap();
    assert_eq!(geometry.client, [1, 2, 39, 29]);
}
