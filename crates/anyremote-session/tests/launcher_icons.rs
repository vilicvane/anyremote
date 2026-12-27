use anyremote_session::{
    Command, ControlRequest, LauncherInfo, RequestId, ServerEvent, WindowAsset, WindowBitmap,
    transport::MAX_MESSAGE_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};

// Exact launcher definitions/variant fields from deployed v4 e8befa531e50dbf4.
// Retain the old reader shape rather than roundtripping only through new types.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LegacyLauncherInfo {
    id: String,
    label: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum LegacyEvent {
    Launchers {
        request_id: RequestId,
        launchers: Vec<LegacyLauncherInfo>,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum LegacyCommand {
    ListLaunchers,
    LaunchApp { launcher_id: String },
}

fn id() -> RequestId {
    RequestId::new(19).unwrap()
}

fn legacy_catalog() -> Value {
    json!({"Launchers":{
        "request_id":19,"launchers":[{"id":"editor-1.local","label":"Editor"}]
    }})
}

fn reply(launcher_id: &str, image: Option<WindowBitmap>) -> ServerEvent {
    ServerEvent::LauncherIcon {
        request_id: id(),
        launcher_id: launcher_id.into(),
        image,
    }
}

#[test]
fn old_catalog_defaults_to_unsupported_and_false_preserves_its_wire_shape() {
    let event: ServerEvent = from_value(legacy_catalog()).unwrap();
    event.validate().unwrap();
    assert_eq!(event.request_id(), Some(id()));
    assert!(matches!(
        event,
        ServerEvent::Launchers {
            launcher_icons: false,
            ..
        }
    ));
    assert_eq!(to_value(event).unwrap(), legacy_catalog());
}

#[test]
fn old_catalog_reader_ignores_support_but_new_variants_require_opt_in() {
    let old: LegacyEvent = from_value(legacy_catalog()).unwrap();
    let mut catalog = legacy_catalog();
    catalog["Launchers"]["launcher_icons"] = json!(true);
    let current: ServerEvent = from_value(catalog).unwrap();
    current.validate().unwrap();
    assert!(matches!(
        current,
        ServerEvent::Launchers {
            launcher_icons: true,
            ..
        }
    ));
    assert_eq!(
        from_value::<LegacyEvent>(to_value(current).unwrap()).unwrap(),
        old
    );
    assert_eq!(
        from_value::<Command>(to_value(LegacyCommand::ListLaunchers).unwrap()).unwrap(),
        Command::ListLaunchers
    );
    let command = Command::ReadLauncherIcon {
        launcher_id: "editor-1.local".into(),
    };
    assert!(from_value::<LegacyCommand>(to_value(command).unwrap()).is_err());
    assert!(from_value::<LegacyEvent>(to_value(reply("editor-1.local", None)).unwrap()).is_err());
}

#[test]
fn capability_is_a_boolean_and_duplicate_fields_are_rejected() {
    for invalid in [Value::Null, json!(1), json!("true")] {
        let mut catalog = legacy_catalog();
        catalog["Launchers"]["launcher_icons"] = invalid;
        assert!(from_value::<ServerEvent>(catalog).is_err());
    }
    assert!(
        serde_json::from_str::<ServerEvent>(
            r#"{"Launchers":{"request_id":19,"launchers":[],"launcher_icons":true,"launcher_icons":false}}"#
        )
        .is_err()
    );
}

#[test]
fn requests_and_available_or_unavailable_replies_are_correlated() {
    let request = ControlRequest {
        id: id(),
        command: Command::ReadLauncherIcon {
            launcher_id: "editor-1.local".into(),
        },
    };
    request.validate().unwrap();
    let wire = to_value(&request).unwrap();
    assert_eq!(from_value::<ControlRequest>(wire.clone()).unwrap(), request);
    let mut zero_id = wire;
    zero_id["id"] = json!(0);
    assert!(from_value::<ControlRequest>(zero_id).is_err());
    for image in [
        None,
        Some(WindowBitmap {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 128],
        }),
    ] {
        let event = reply("editor-1.local", image);
        event.validate().unwrap();
        assert_eq!(event.request_id(), Some(id()));
        let wire = to_value(&event).unwrap();
        assert_eq!(from_value::<ServerEvent>(wire.clone()).unwrap(), event);
        let mut zero_id = wire;
        zero_id["LauncherIcon"]["request_id"] = json!(0);
        assert!(from_value::<ServerEvent>(zero_id).is_err());
    }
}

#[test]
fn both_directions_use_the_existing_configured_launcher_id_rules() {
    for value in [
        "editor-1.local".into(),
        "X_9".into(),
        "a".repeat(128),
        String::new(),
        "a".repeat(129),
        "two words".into(),
        "C:\\editor.exe".into(),
        "dir/editor".into(),
        "bad\0id".into(),
        "图标".into(),
    ] {
        let valid = LauncherInfo {
            id: value.clone(),
            label: "Editor".into(),
        }
        .validate()
        .is_ok();
        let request = ControlRequest {
            id: id(),
            command: Command::ReadLauncherIcon {
                launcher_id: value.clone(),
            },
        };
        assert_eq!(request.validate().is_ok(), valid, "request {value:?}");
        assert_eq!(
            reply(&value, None).validate().is_ok(),
            valid,
            "reply {value:?}"
        );
    }
}

#[test]
fn launcher_and_window_icons_share_pixel_shape_limits() {
    for (width, height, bytes, valid) in [
        (1, 1, 4, true),
        (48, 48, 48 * 48 * 4, true),
        (128, 128, 128 * 128 * 4, true),
        (128, 1, 128 * 4, true),
        (0, 1, 0, false),
        (1, 0, 0, false),
        (129, 1, 129 * 4, false),
        (1, 129, 129 * 4, false),
        (1, 1, 3, false),
        (1, 1, 5, false),
        (u32::MAX, u32::MAX, 0, false),
    ] {
        let image = WindowBitmap {
            width,
            height,
            rgba: vec![0; bytes],
        };
        let launcher = reply("editor", Some(image.clone()));
        let window = ServerEvent::WindowAsset {
            request_id: id(),
            window_id: 7,
            asset: WindowAsset::Icon(image),
        };
        assert_eq!(launcher.validate().is_ok(), valid);
        assert_eq!(window.validate().is_ok(), valid);
    }
}

#[test]
fn bounded_base64_fits_control_messages_and_diagnostics_omit_pixels() {
    let event = reply(
        "editor",
        Some(WindowBitmap {
            width: 128,
            height: 128,
            rgba: vec![0xab; 128 * 128 * 4],
        }),
    );
    event.validate().unwrap();
    let bytes = serde_json::to_vec(&event).unwrap();
    assert!(bytes.len() < MAX_MESSAGE_BYTES);
    assert_eq!(
        serde_json::from_slice::<ServerEvent>(&bytes).unwrap(),
        event
    );
    assert_eq!(
        event.diagnostic(),
        json!({"LauncherIcon":{"request_id":19,"launcher_id":"editor","available":true}})
    );
    assert_eq!(
        reply("editor", None).diagnostic()["LauncherIcon"]["available"],
        false
    );
    assert!(!format!("{event:?}").contains("rgba"));
    for invalid in [
        "not-base64!".into(),
        "A".repeat((128 * 128 * 4usize).div_ceil(3) * 4 + 4),
    ] {
        let mut wire = to_value(&event).unwrap();
        wire["LauncherIcon"]["image"]["rgba"] = json!(invalid);
        assert!(from_value::<ServerEvent>(wire).is_err());
    }
}
