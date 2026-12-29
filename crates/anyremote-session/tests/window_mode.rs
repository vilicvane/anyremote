use anyremote_session::{
    Command, ControlRequest, RequestId, ServerEvent, WindowInfo, WindowMode, WindowModeAction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};

// Exact Welcome fields from frozen v4 commit
// 79abb6504681c4066e469c38d3b1cb2558d46daf. The old reader has no capability field.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum LegacyEvent {
    Welcome {
        version: u32,
        session_id: u64,
        connection_id: u64,
        clipboard_exchange: bool,
        app_audio: bool,
        microphone: bool,
    },
}

fn welcome() -> Value {
    json!({"Welcome": {
        "version": 4, "session_id": 1, "connection_id": 2,
        "clipboard_exchange": false, "app_audio": false, "microphone": false,
    }})
}

fn window() -> Value {
    json!({
        "window_id": 8, "app_id": 1, "role": "Independent", "parent_window_id": null,
        "title": "source", "process_id": 20, "dpi": 96, "monitor_dpi": 96,
        "geometry": {
            "position_revision": 2, "layout_revision": 4, "input_revision": 13,
            "window": [100, 100, 740, 580], "client": [108, 131, 732, 572],
            "capture_origin": [100, 100],
        },
        "visible": true, "enabled": true, "minimized": false, "foreground": false,
    })
}

#[test]
fn old_welcome_disables_mode_control_and_false_is_not_serialized() {
    let event: ServerEvent = from_value(welcome()).unwrap();
    event.validate().unwrap();
    assert!(matches!(
        event,
        ServerEvent::Welcome {
            window_close: false,
            window_mode_control: false,
            ..
        }
    ));
    assert!(
        to_value(event).unwrap()["Welcome"]
            .get("window_mode_control")
            .is_none()
    );
}

#[test]
fn frozen_v4_welcome_reader_ignores_the_opt_in_capability() {
    let old: LegacyEvent = from_value(welcome()).unwrap();
    let mut value = welcome();
    value["Welcome"]["window_mode_control"] = json!(true);
    let current: ServerEvent = from_value(value.clone()).unwrap();
    current.validate().unwrap();
    assert!(matches!(
        current,
        ServerEvent::Welcome {
            window_close: false,
            window_mode_control: true,
            ..
        }
    ));
    assert_eq!(
        from_value::<LegacyEvent>(to_value(current).unwrap()).unwrap(),
        old
    );
    for invalid in [Value::Null, json!(1), json!("true")] {
        value["Welcome"]["window_mode_control"] = invalid;
        assert!(from_value::<ServerEvent>(value.clone()).is_err());
    }
}

#[test]
fn missing_mode_is_unknown_and_each_native_mode_roundtrips() {
    let unknown: WindowInfo = from_value(window()).unwrap();
    assert_eq!(unknown.mode, None);
    assert_eq!(to_value(&unknown).unwrap(), window());
    for mode in [
        WindowMode::Normal,
        WindowMode::Maximized,
        WindowMode::Minimized,
    ] {
        let mut current = unknown.clone();
        current.mode = Some(mode);
        current.minimized = mode == WindowMode::Minimized;
        current.validate().unwrap();
        let wire = to_value(&current).unwrap();
        assert_eq!(from_value::<WindowInfo>(wire).unwrap(), current);
    }
    let mut value = window();
    value["mode"] = Value::Null;
    assert_eq!(from_value::<WindowInfo>(value.clone()).unwrap(), unknown);
    value["mode"] = json!("Fullscreen");
    assert!(from_value::<WindowInfo>(value).is_err());
}

#[test]
fn known_mode_cannot_contradict_the_existing_minimized_observation() {
    for mode in [
        WindowMode::Normal,
        WindowMode::Maximized,
        WindowMode::Minimized,
    ] {
        let mut value = window();
        value["mode"] = to_value(mode).unwrap();
        value["minimized"] = json!(mode != WindowMode::Minimized);
        assert!(from_value::<WindowInfo>(value).unwrap().validate().is_err());
    }
    // Older readers supply minimized without any richer mode observation.
    let mut old = window();
    old["minimized"] = json!(true);
    from_value::<WindowInfo>(old).unwrap().validate().unwrap();
}

#[test]
fn all_mode_actions_keep_their_nonzero_attachment_and_intent_generation() {
    for action in [
        WindowModeAction::Minimize,
        WindowModeAction::Maximize,
        WindowModeAction::Restore,
        WindowModeAction::ShowNormal,
    ] {
        let request = ControlRequest {
            id: RequestId::new(11).unwrap(),
            command: Command::SetWindowMode {
                attachment: 7,
                generation: u64::MAX,
                action,
            },
        };
        request.validate().unwrap();
        let wire = to_value(&request).unwrap();
        assert_eq!(from_value::<ControlRequest>(wire.clone()).unwrap(), request);
        for field in ["attachment", "generation"] {
            let mut invalid = wire.clone();
            invalid["command"]["SetWindowMode"][field] = json!(0);
            assert!(
                from_value::<ControlRequest>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
}

#[test]
fn mode_results_are_correlated_observations_with_nonzero_lifetimes() {
    for mode in [
        WindowMode::Normal,
        WindowMode::Maximized,
        WindowMode::Minimized,
    ] {
        let request_id = RequestId::new(11).unwrap();
        let event = ServerEvent::WindowModeResult {
            request_id,
            attachment: 7,
            generation: 3,
            mode,
        };
        event.validate().unwrap();
        assert_eq!(event.request_id(), Some(request_id));
        let wire = to_value(&event).unwrap();
        assert_eq!(from_value::<ServerEvent>(wire.clone()).unwrap(), event);
        assert_eq!(event.diagnostic(), wire);
        for field in ["attachment", "generation"] {
            let mut invalid = wire.clone();
            invalid["WindowModeResult"][field] = json!(0);
            assert!(
                from_value::<ServerEvent>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut push = wire;
        push["WindowModeResult"]["request_id"] = json!(0);
        assert!(from_value::<ServerEvent>(push).is_err());
    }
}

#[test]
fn additive_fields_remain_tolerated_but_unknown_actions_and_modes_do_not() {
    let request = json!({"id":11,"command":{"SetWindowMode":{
        "attachment":7,"generation":3,"action":"Restore","future_observation":true,
    }}});
    from_value::<ControlRequest>(request.clone())
        .unwrap()
        .validate()
        .unwrap();
    let mut invalid = request;
    invalid["command"]["SetWindowMode"]["action"] = json!("Toggle");
    assert!(from_value::<ControlRequest>(invalid).is_err());
    let mut event = json!({"WindowModeResult":{
        "request_id":11,"attachment":7,"generation":3,"mode":"Maximized",
        "future_observation":true,
    }});
    from_value::<ServerEvent>(event.clone())
        .unwrap()
        .validate()
        .unwrap();
    event["WindowModeResult"]["mode"] = json!("Hidden");
    assert!(from_value::<ServerEvent>(event).is_err());
}

#[test]
fn client_telemetry_capability_is_backwards_compatible_and_validates_batches() {
    let legacy: ServerEvent = from_value(welcome()).unwrap();
    assert!(matches!(
        legacy,
        ServerEvent::Welcome {
            client_telemetry: false,
            ..
        }
    ));
    assert!(
        to_value(legacy).unwrap()["Welcome"]
            .get("client_telemetry")
            .is_none()
    );

    let ok = ControlRequest {
        id: RequestId::new(12).unwrap(),
        command: Command::ReportClientDiagnostics {
            lines: vec![
                "video decoder active: attachment=6 backend=d3d11(H.264) size=1920x1080".into(),
            ],
        },
    };
    ok.validate().unwrap();
    let ack = ServerEvent::ClientDiagnosticsRecorded {
        request_id: RequestId::new(12).unwrap(),
    };
    assert_eq!(ack.request_id(), RequestId::new(12));
    ack.validate().unwrap();

    for bad_lines in [
        vec![],
        vec!["".into()],
        vec!["a\nb".into()],
        vec!["a\rb".into()],
        vec!["a\0b".into()],
        vec!["x".repeat(1025)],
        vec!["ok".into(); 33],
    ] {
        let bad = ControlRequest {
            id: RequestId::new(13).unwrap(),
            command: Command::ReportClientDiagnostics { lines: bad_lines },
        };
        assert!(bad.validate().is_err());
    }
}

#[test]
fn client_identity_capability_is_backwards_compatible_and_validates_name() {
    let legacy: ServerEvent = from_value(welcome()).unwrap();
    assert!(matches!(
        legacy,
        ServerEvent::Welcome {
            client_identity: false,
            ..
        }
    ));
    assert!(
        to_value(legacy).unwrap()["Welcome"]
            .get("client_identity")
            .is_none()
    );

    let ok = ControlRequest {
        id: RequestId::new(14).unwrap(),
        command: Command::IdentifyClient {
            name: "WSH-SURFACE".into(),
        },
    };
    ok.validate().unwrap();
    let ack = ServerEvent::ClientIdentified {
        request_id: RequestId::new(14).unwrap(),
    };
    assert_eq!(ack.request_id(), RequestId::new(14));
    ack.validate().unwrap();

    for bad_name in [
        "".into(),
        "   ".into(),
        "host\nname".into(),
        "host\0name".into(),
        "a".repeat(65),
    ] {
        let bad = ControlRequest {
            id: RequestId::new(15).unwrap(),
            command: Command::IdentifyClient { name: bad_name },
        };
        assert!(bad.validate().is_err());
    }
}
