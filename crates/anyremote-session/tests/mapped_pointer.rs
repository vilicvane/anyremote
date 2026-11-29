use anyremote_session::{InputRequest, ServerEvent};
use serde_json::{Value, from_value, json, to_value};

fn request(id: u64, command: Value, over: Value) -> Value {
    json!({"id": id, "attachment": 1, "gesture": {"press": 5, "over": over}, "command": command})
}

fn origin() -> Value {
    json!({"attachment": 1, "mapping_id": 2, "point": [17, 23]})
}

fn button(down: bool, point: [i32; 2]) -> Value {
    json!({"Button": {"epoch": 3, "mapping_id": 2, "button": "Left", "point": point, "down": down}})
}

fn valid(value: &Value) -> bool {
    from_value::<InputRequest>(value.clone()).is_ok_and(|r| r.validate().is_ok())
}

#[test]
fn one_press_retains_signed_source_position_across_leave_and_drop() {
    let other = json!({"attachment": 9, "mapping_id": 41, "point": [22, 14]});
    let motion = json!({"PointerMove": {"epoch": 3, "mapping_id": 2, "point": [-160, 55]}});
    for sample in [
        request(5, button(true, [17, 23]), origin()),
        request(6, motion.clone(), other.clone()),
        request(7, motion.clone(), Value::Null),
        request(8, motion, other.clone()),
        request(9, button(false, [-160, 55]), other),
        request(9, button(false, [-160, 55]), Value::Null),
    ] {
        assert!(valid(&sample));
        assert_eq!(
            to_value(from_value::<InputRequest>(sample.clone()).unwrap()).unwrap(),
            sample
        );
    }
}

#[test]
fn down_requires_the_original_request_and_exact_mapped_pixel() {
    for command in [
        button(true, [17, 23]),
        json!({"BeginClick": {"epoch": 3,"sequence": 1,"mapping_id": 2,"point": [17,23],"button":"Left"}}),
    ] {
        let down = request(5, command.clone(), origin());
        assert!(valid(&down));
        for (field, wrong) in [
            ("attachment", json!(2)),
            ("mapping_id", json!(3)),
            ("point", json!([17, 22])),
        ] {
            let mut bad = down.clone();
            bad["gesture"]["over"][field] = wrong;
            assert!(!valid(&bad));
        }
        assert!(!valid(&request(4, command.clone(), origin())));
        assert!(!valid(&request(5, command, Value::Null)));
    }
}

#[test]
fn additional_button_uses_the_existing_press_without_restarting_the_epoch() {
    let mut chord = button(true, [-9, 401]);
    chord["Button"]["button"] = json!("Right");
    assert!(valid(&request(6, chord, Value::Null)));
    let reset = json!({"BeginClick":{"epoch":3,"sequence":1,"mapping_id":2,"point":[17,23],"button":"Right"}});
    assert!(!valid(&request(6, reset, origin())));
}

#[test]
fn observed_motion_names_its_original_press_and_a_destination_in_its_own_frame() {
    let command = json!({"PointerMove":{"epoch":3,"mapping_id":2,"point":[-9,23]}});
    for over in [origin(), Value::Null] {
        let mut m = request(6, command.clone(), over);
        m["observe_root_drag"] = json!(4);
        assert!(valid(&m));
        m["observe_root_drag"] = json!(5);
        assert!(!valid(&m));
        m["observe_root_drag"] = json!(4);
        m["gesture"]["over"] = json!({"attachment":2,"mapping_id":2,"point":[1,3]});
        assert!(valid(&m));
    }
    let mut offer = json!({"WindowHitTest":{"request_id":4,"attachment":1,"mapping_id":2,
        "window_id":7,"point":[17,23],"hit":"Client","supports_root_drag":true,
        "supports_source_landing":true}});
    let decode = |v: Value| from_value::<ServerEvent>(v).unwrap().validate().is_ok();
    assert!(!decode(offer.clone()));
    offer["WindowHitTest"]["supports_ordered_release"] = json!(true);
    assert!(decode(offer.clone()));
    let legacy = from_value::<ServerEvent>(offer.clone()).unwrap();
    assert!(
        to_value(legacy).unwrap()["WindowHitTest"]
            .get("layout_generation")
            .is_none()
    );
    offer["WindowHitTest"]["layout_generation"] = json!(3);
    assert!(decode(offer.clone()));
    offer["WindowHitTest"]["supports_source_landing"] = json!(false);
    assert!(!decode(offer.clone()));
    offer["WindowHitTest"]["supports_source_landing"] = json!(true);
    offer["WindowHitTest"]["layout_generation"] = json!(0);
    assert!(!decode(offer));
}

#[test]
fn modifier_offer_is_per_press_and_requires_ordered_release() {
    let mut offer = json!({"WindowHitTest":{"request_id":4,"attachment":1,"mapping_id":2,
        "window_id":7,"point":[17,23],"hit":"Client","supports_root_drag":true}});
    let old: ServerEvent = from_value(offer.clone()).unwrap();
    assert!(matches!(
        old,
        ServerEvent::WindowHitTest {
            preserves_drag_modifiers: false,
            ..
        }
    ));
    offer["WindowHitTest"]["preserves_drag_modifiers"] = json!(true);
    assert!(
        from_value::<ServerEvent>(offer.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    offer["WindowHitTest"]["supports_ordered_release"] = json!(true);
    assert!(from_value::<ServerEvent>(offer).unwrap().validate().is_ok());
}

#[test]
fn only_unambiguous_ctrl_and_shift_are_drag_modifiers() {
    let modifier = |virtual_key, scan_code, extended| {
        anyremote_session::KeyIdentity {
            virtual_key,
            scan_code,
            extended,
        }
        .is_drag_modifier()
    };
    for (vk, scan, extended) in [
        (0x10, 0x2a, false),
        (0xa1, 0x36, false),
        (0x11, 0x1d, true),
        (0xa2, 0x1d, false),
        (0xa3, 0, true),
    ] {
        assert!(modifier(vk, scan, extended));
    }
    for (vk, scan, extended) in [
        (0xa0, 0x36, false),
        (0xa1, 0x36, true),
        (0xa3, 0x1d, false),
        (0xa2, 0x10, false),
        (0x11, 0, false),
        (0x12, 0x38, false),
        (0x5b, 0x5b, true),
        (0x51, 0x1d, false),
    ] {
        assert!(!modifier(vk, scan, extended));
    }
}

#[test]
fn invalid_endpoints_and_mixed_input_modes_are_rejected() {
    let up = request(6, button(false, [-9, 23]), origin());
    for (field, wrong) in [
        ("attachment", json!(0)),
        ("mapping_id", json!(0)),
        ("point", json!([-1, 4])),
        ("point", json!([0, 16384])),
    ] {
        let mut bad = up.clone();
        bad["gesture"]["over"][field] = wrong;
        assert!(!valid(&bad));
    }
    for (field, wrong) in [
        ("observe_root_drag", json!(1)),
        ("observe_root_resize", json!(true)),
        ("id", json!(5)),
    ] {
        let mut bad = up.clone();
        bad[field] = wrong;
        assert!(!valid(&bad));
    }
    assert!(!valid(&request(6, json!("Release"), origin())));
}

#[test]
fn old_messages_remain_unnegotiated_and_round_trip_without_the_extension() {
    let old = json!({"id":5,"attachment":1,"command":button(true,[17,23])});
    let decoded: InputRequest = from_value(old.clone()).unwrap();
    assert!(decoded.gesture.is_none());
    assert_eq!(to_value(decoded).unwrap(), old);
    let mut welcome = json!({"Welcome":{"version":anyremote_session::PROTOCOL_VERSION,
        "session_id":1,"connection_id":2,"clipboard_exchange":false,"app_audio":false,
        "app_audio_opus10":false,"microphone":false}});
    for advertised in [false, true] {
        if advertised {
            welcome["Welcome"]["mapped_pointer_gestures"] = json!(true);
        }
        let decoded: ServerEvent = from_value(welcome.clone()).unwrap();
        assert!(
            matches!(decoded, ServerEvent::Welcome { mapped_pointer_gestures, .. } if mapped_pointer_gestures == advertised)
        );
        assert_eq!(to_value(decoded).unwrap(), welcome);
    }
}
