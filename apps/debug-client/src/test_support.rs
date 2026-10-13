use anyremote_session::{Geometry, WindowInfo, media::VideoHeader};

pub fn header(mapping: u64, revision: u64) -> VideoHeader {
    VideoHeader {
        attachment: 10,
        window_id: 20,
        mapping_id: mapping,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: revision,
            window: [0, 0, 100, 100],
            client: [0, 0, 100, 100],
            capture_origin: [0, 0],
        },
        surfaces: vec![anyremote_session::media::SurfaceMapping {
            window_id: 20,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: revision,
                window: [0, 0, 100, 100],
                client: [0, 0, 100, 100],
                capture_origin: [0, 0],
            },
            enabled: true,
            foreground: true,
            capture_timestamp_100ns: 1,
        }],
        stream_id: 10,
        generation: 1,
        sequence: mapping,
        size: [100, 100],
        frame_rate: [60, 1],
        timestamp_100ns: mapping as i64,
        capture_timestamp_100ns: mapping as i64,
        duration_100ns: 1,
        keyframe: true,
    }
}
pub fn window(foreground: bool, revision: u64) -> WindowInfo {
    WindowInfo {
        window_id: 20,
        app_id: 1,
        role: anyremote_session::WindowRole::Independent,
        parent_window_id: None,
        title: "fixture".into(),
        process_id: 1,
        geometry: header(1, revision).geometry,
        visible: true,
        enabled: true,
        minimized: false,
        foreground,
    }
}
