use anyremote_session::{
    Attachment, RequestId, ServerEvent, ViewInfo, ViewTarget, WindowFrame, WindowInfo,
};

// Frozen v4 reader definitions from 79abb6504681c4066e469c38d3b1cb2558d46daf,
// crates/anyremote-session/src/protocol.rs. Keep this old model unchanged: using
// the current WindowInfo for both ends would not test old-reader compatibility.
mod v4 {
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Geometry {
        pub position_revision: u64,
        pub layout_revision: u64,
        pub input_revision: u64,
        pub window: [i32; 4],
        pub client: [i32; 4],
        pub capture_origin: [i32; 2],
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct WindowInfo {
        pub window_id: u64,
        pub app_id: u64,
        pub role: WindowRole,
        pub parent_window_id: Option<u64>,
        pub title: String,
        pub process_id: u32,
        pub dpi: u32,
        pub monitor_dpi: u32,
        pub geometry: Geometry,
        pub visible: bool,
        pub enabled: bool,
        pub minimized: bool,
        pub foreground: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum WindowRole {
        Independent,
        Owned,
        Menu,
    }
}

fn legacy_window() -> v4::WindowInfo {
    v4::WindowInfo {
        window_id: 8,
        app_id: 1,
        role: v4::WindowRole::Independent,
        parent_window_id: None,
        title: "source".into(),
        process_id: 20,
        dpi: 144,
        monitor_dpi: 192,
        geometry: v4::Geometry {
            position_revision: 2,
            layout_revision: 4,
            input_revision: 13,
            window: [-100, 20, 540, 500],
            client: [-98, 50, 538, 498],
            capture_origin: [-100, 20],
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground: false,
    }
}

#[test]
fn directory_translation_is_optional_and_visible_only_as_geometry_to_an_old_reader() {
    #[derive(serde::Deserialize)]
    enum LegacyEvent {
        WindowChanged { window: v4::WindowInfo },
    }
    let mut legacy = legacy_window();
    legacy.foreground = true;
    let plain = serde_json::json!({"WindowChanged": {"window": legacy}});
    let mut event: ServerEvent = serde_json::from_value(plain).unwrap();
    assert!(matches!(
        event,
        ServerEvent::WindowChanged {
            root_translation: None,
            ..
        }
    ));
    let tag = anyremote_session::RootTranslation {
        attachment: 12,
        press: RequestId::new(36).unwrap(),
        caption_drag: false,
    };
    if let ServerEvent::WindowChanged {
        root_translation, ..
    } = &mut event
    {
        *root_translation = Some(tag);
    }
    event.validate().unwrap();
    let bytes = serde_json::to_vec(&event).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("caption_drag"));
    let LegacyEvent::WindowChanged { window } = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(window, legacy);
    assert_eq!(
        serde_json::from_slice::<ServerEvent>(&bytes).unwrap(),
        event
    );
    if let ServerEvent::WindowChanged { window, .. } = &mut event {
        window.foreground = false;
    }
    assert!(event.validate().is_err());
}

#[test]
fn caption_feedback_is_optional_for_both_generations_of_translation_readers() {
    #[derive(serde::Deserialize)]
    struct OldTranslation {
        attachment: u64,
        press: RequestId,
    }
    let old = serde_json::json!({"attachment": 3, "press": 7});
    let mut tag: anyremote_session::RootTranslation = serde_json::from_value(old.clone()).unwrap();
    assert!(!tag.caption_drag);
    assert_eq!(serde_json::to_value(tag).unwrap(), old);
    tag.caption_drag = true;
    let bytes = serde_json::to_vec(&tag).unwrap();
    let legacy: OldTranslation = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        (legacy.attachment, legacy.press),
        (tag.attachment, tag.press)
    );
    assert_eq!(
        serde_json::from_slice::<anyremote_session::RootTranslation>(&bytes).unwrap(),
        tag
    );
}

fn window() -> WindowInfo {
    serde_json::from_value(serde_json::to_value(legacy_window()).unwrap()).unwrap()
}

#[test]
fn old_v4_windows_read_as_unknown_and_write_without_a_new_field() {
    let legacy = serde_json::to_value(legacy_window()).unwrap();
    let current = window();
    current.validate().unwrap();
    assert_eq!(current.frame, None);
    assert_eq!(serde_json::to_value(current).unwrap(), legacy);
}

#[test]
fn source_process_lifetime_is_optional_and_preserves_adjacent_filetimes() {
    let mut info = window();
    assert_eq!(info.process_start_time, None);
    for time in [134404018808283962, 134404018808283963] {
        info.process_start_time = Some(time);
        info.validate().unwrap();
        let wire = serde_json::to_vec(&info).unwrap();
        assert_eq!(serde_json::from_slice::<WindowInfo>(&wire).unwrap(), info);
        assert_eq!(
            serde_json::from_slice::<v4::WindowInfo>(&wire).unwrap(),
            legacy_window()
        );
    }
    info.process_start_time = Some(0);
    assert!(info.validate().is_err());
}

#[test]
fn app_group_id_is_optional_and_ignored_by_frozen_v4_readers() {
    let mut info = window();
    assert_eq!(info.app_group_id, None);
    info.app_group_id = Some("grp-0123456789abcdef0123456789abcdef".into());
    info.validate().unwrap();
    let wire = serde_json::to_vec(&info).unwrap();
    assert_eq!(serde_json::from_slice::<WindowInfo>(&wire).unwrap(), info);
    assert_eq!(
        serde_json::from_slice::<v4::WindowInfo>(&wire).unwrap(),
        legacy_window()
    );
    info.app_group_id = Some("invalid with spaces".into());
    assert!(info.validate().is_err());
}

#[test]
fn popup_anchor_remote_is_optional_and_ignored_by_frozen_v4_readers() {
    let mut info = window();
    assert_eq!(info.popup_anchor_remote, None);
    info.transient_popup = true;
    info.popup_anchor_remote = Some([1842, 1054]);
    info.validate().unwrap();
    let wire = serde_json::to_vec(&info).unwrap();
    assert_eq!(serde_json::from_slice::<WindowInfo>(&wire).unwrap(), info);
    assert_eq!(
        serde_json::from_slice::<v4::WindowInfo>(&wire).unwrap(),
        legacy_window()
    );
}

#[test]
fn frozen_v4_reader_ignores_every_combination_of_new_frame_flags() {
    for bits in 0..16 {
        let mut current = window();
        current.frame = Some(WindowFrame {
            system_caption: bits & 1 != 0,
            can_minimize: bits & 2 != 0,
            can_maximize: bits & 4 != 0,
            can_resize: bits & 8 != 0,
        });
        let wire = serde_json::to_vec(&current).unwrap();
        let old: v4::WindowInfo = serde_json::from_slice(&wire).unwrap();
        assert_eq!(old, legacy_window());
        assert_eq!(
            serde_json::from_slice::<WindowInfo>(&wire).unwrap(),
            current
        );
        // A legacy relay loses metadata; it must become unknown, never false.
        let relayed: WindowInfo =
            serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(relayed.frame, None);
    }
}

#[test]
fn known_no_system_controls_is_distinct_from_unknown() {
    let unknown = window();
    let mut known = unknown.clone();
    known.frame = Some(WindowFrame {
        system_caption: false,
        can_minimize: false,
        can_maximize: false,
        can_resize: false,
    });
    assert_ne!(known, unknown);
    let mut explicit_null = serde_json::to_value(&unknown).unwrap();
    explicit_null["frame"] = serde_json::Value::Null;
    assert_eq!(
        serde_json::from_value::<WindowInfo>(explicit_null).unwrap(),
        unknown
    );
    assert!(serde_json::to_value(known).unwrap()["frame"].is_object());
}

#[test]
fn present_frame_requires_all_four_boolean_observations() {
    let mut value = serde_json::to_value(window()).unwrap();
    let fields = [
        "system_caption",
        "can_minimize",
        "can_maximize",
        "can_resize",
    ];
    let valid = serde_json::json!({
        "system_caption": true,
        "can_minimize": false,
        "can_maximize": true,
        "can_resize": false,
    });
    for field in fields {
        value["frame"] = valid.clone();
        value["frame"].as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<WindowInfo>(value.clone()).is_err());
        value["frame"] = valid.clone();
        value["frame"][field] = serde_json::json!(1);
        assert!(serde_json::from_value::<WindowInfo>(value.clone()).is_err());
    }
}

#[test]
fn frame_survives_catalog_change_and_attachment_envelopes() {
    let mut window = window();
    window.frame = Some(WindowFrame {
        system_caption: true,
        can_minimize: true,
        can_maximize: false,
        can_resize: true,
    });
    let request_id = RequestId::new(19).unwrap();
    for event in [
        ServerEvent::Windows {
            request_id,
            windows: vec![window.clone()],
        },
        ServerEvent::WindowChanged {
            root_translation: None,
            window: window.clone(),
        },
        ServerEvent::Attached {
            request_id,
            attachment: Attachment {
                id: 2,
                connection_id: 3,
                target: ViewTarget::Window {
                    app_id: window.app_id,
                    window_id: window.window_id,
                },
            },
            view: ViewInfo::Window(window),
            selected: true,
        },
    ] {
        event.validate().unwrap();
        let decoded: ServerEvent =
            serde_json::from_slice(&serde_json::to_vec(&event).unwrap()).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded, event);
    }
}
