use anyremote_session::{Command, ControlRequest, MappedWindowLayoutEntry, RequestId, ServerEvent};
use serde_json::json;

#[test]
fn only_one_entry_per_attachment_and_one_origin_for_the_selected_view() {
    let a = MappedWindowLayoutEntry {
        attachment: 1,
        mapping_id: 8,
        origin: [0, 0],
        size: [900, 640],
    };
    let b = MappedWindowLayoutEntry {
        attachment: 2,
        mapping_id: 21,
        origin: [-700, -18],
        size: [720, 400],
    };
    let check = |anchor, windows: Vec<MappedWindowLayoutEntry>| {
        let id = RequestId::new(3).unwrap();
        let request = ControlRequest {
            id,
            command: Command::SetMappedWindowLayout {
                workspace: None,
                anchor,
                generation: 1,
                windows: windows.clone(),
            },
        };
        let reply = ServerEvent::MappedWindowLayout {
            request_id: id,
            anchor,
            generation: 1,
            windows,
            workspace_origin: [0, 0],
        };
        assert_eq!(reply.request_id(), Some(id));
        assert_eq!(request.validate().is_ok(), reply.validate().is_ok());
        request.validate().is_ok()
    };
    assert!(check(1, vec![b, a]));
    assert!(!check(2, vec![b, a]));
    assert!(!check(1, vec![a, a]));
    assert!(!check(
        1,
        vec![
            a,
            MappedWindowLayoutEntry {
                origin: [i32::MAX, 0],
                ..b
            }
        ]
    ));
    assert!(!check(
        1,
        vec![a, MappedWindowLayoutEntry { mapping_id: 0, ..b }]
    ));
    assert!(!check(
        1,
        vec![a, MappedWindowLayoutEntry { size: [0, 80], ..b }]
    ));
}

#[test]
fn layout_and_pointer_authority_are_negotiated_separately() {
    let mut welcome = json!({"Welcome":{"version":4,"session_id":1,"connection_id":7,
        "clipboard_exchange":false,"app_audio":false,"microphone":false}});
    for enabled in [false, true] {
        if enabled {
            welcome["Welcome"]["mapped_window_layout"] = json!(true);
        }
        let event: ServerEvent = serde_json::from_value(welcome.clone()).unwrap();
        assert!(
            matches!(event, ServerEvent::Welcome {mapped_window_layout, mapped_pointer_gestures:false, ..} if mapped_window_layout == enabled)
        );
    }
}

#[test]
fn mirrored_monitors_keep_negative_coordinates_and_real_work_area() {
    use anyremote_session::{ViewerWorkspace, WorkspaceMonitor};
    let primary = WorkspaceMonitor {
        bounds: [0, 0, 3840, 2160],
        work: [0, 0, 3840, 2064],
        dpi: 192,
    };
    let other = WorkspaceMonitor {
        bounds: [-1920, 450, 0, 1530],
        work: [-1880, 450, 0, 1530],
        dpi: 120,
    };
    let mut workspace = ViewerWorkspace {
        monitors: vec![primary, other],
        anchor_origin: [-10, 500],
    };
    workspace.validate().unwrap();
    workspace.monitors[1].bounds[2] = 1;
    assert!(workspace.validate().is_err());
    workspace.monitors[1] = other;
    workspace.monitors[1].work[1] = 449;
    assert!(workspace.validate().is_err());
    workspace.monitors[1].bounds = [i32::MIN, 0, i32::MAX, 2160];
    assert!(workspace.validate().is_err());
}
