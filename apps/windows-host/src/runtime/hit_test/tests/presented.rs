use super::*;
use crate::{family::Member, window_stream::geometry};
use anyremote_session::{
    Attachment,
    media::{SurfaceMapping, VideoHeader, ViewMapping},
};

// Exercise the real frame-binding and pointer routes. The small Annex B payload
// only supplies framing for the mapping; no video or input device is needed.
fn picture(source: &WindowSnapshot, attachment: u64, sequence: u64) -> VideoFrame {
    let geometry = geometry(source, [source.client.left, source.client.top]);
    let window_id = source.id.value();
    VideoFrame {
        header: VideoHeader {
            attachment,
            mapping_id: 1,
            mapping: ViewMapping::Window {
                window_id,
                surfaces: vec![SurfaceMapping {
                    window_id,
                    geometry: geometry.clone(),
                    enabled: source.enabled,
                    foreground: source.foreground,
                    capture_timestamp_100ns: 0,
                }],
                geometry,
            },
            stream_id: 1,
            generation: 1,
            sequence,
            size: [source.client.width(), source.client.height()],
            frame_rate: [60, 1],
            timestamp_100ns: 0,
            capture_timestamp_100ns: 0,
            duration_100ns: 1,
            keyframe: false,
            codec: anyremote_session::media::VideoCodec::H264,
        },
        h264: vec![0, 0, 1, 0x41],
        alpha: None,
    }
}

#[test]
fn only_a_read_only_hit_on_the_same_changed_window_can_use_a_new_frame() {
    native_test_desktop::run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let root = Window::root();
        let marker = Window::new(None, [10, 10, 16, 16], HTCLIENT as i32);
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(root.hwnd).unwrap();
        let marker_target = tracker.track(marker.hwnd).unwrap();
        native_test_desktop::location_marker(&tracker, &marker_target);
        let snapshot = || {
            native_test_desktop::snapshot_before(
                &tracker,
                &target,
                Instant::now() + Duration::from_secs(2),
            )
        };
        let mut member = Member {
            target: target.clone(),
            snapshot: snapshot(),
            app_id: 1,
            app_name: None,
            app_group_id: None,
            parent: None,
            role: WindowRole::Independent,
            no_activate: false,
            click_through: false,
            transient_popup: false,
            popup_anchor_remote: None,
            floating_overlay: false,
            z_order: 0,
        };
        let identity = Attachment {
            id: 7,
            connection_id: 3,
            target: ViewTarget::Window {
                app_id: 1,
                window_id: target.id().value(),
            },
        };
        let mut stream = WindowStream::new(
            identity.clone(),
            &target,
            std::slice::from_ref(&member),
            Rc::new(RefCell::new(MediaProcess::idle_test_worker())),
            false,
        )
        .unwrap();
        let publish = |stream: &mut WindowStream, source: &WindowSnapshot, revision| {
            stream
                .complete(revision, picture(source, identity.id, revision))
                .unwrap()
                .unwrap()
                .1
                .header
                .mapping_id
        };
        let first = publish(&mut stream, &member.snapshot, 1);
        let point = [25, 30];
        assert_eq!(stream.hit_point(first, point).unwrap().0.id, target.id());

        // SAFETY: move only our own window on a private non-input desktop.
        unsafe {
            SetWindowPos(
                root.hwnd,
                None,
                237,
                165,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap()
        };
        native_test_desktop::location_marker(&tracker, &marker_target);
        let after = snapshot();
        assert_ne!(after.client.left, member.snapshot.client.left);
        assert_eq!(
            control_error_code(&stream.hit_point(first, point).unwrap_err()),
            ErrorCode::StaleGeometry
        );
        assert_eq!(
            control_error_code(&stream.pointer(first, point).unwrap_err()),
            ErrorCode::InvalidRequest
        );
        for (mapping, location) in [(first + 1, point), (first, [-2, -2])] {
            assert_eq!(
                control_error_code(&stream.hit_point(mapping, location).unwrap_err()),
                ErrorCode::InvalidRequest
            );
        }
        let query = Command::WindowHitTest {
            detached_feedback: false,
            presented_landings: false,
            layout_generation: None,
            attachment: identity.id,
            mapping_id: first,
            window_id: target.id().value(),
            point,
        };
        assert_eq!(control_error_attachment(&query), Some(identity.id));
        member.snapshot = after;
        stream.observe(std::slice::from_ref(&member)).unwrap();
        let fresh = publish(&mut stream, &member.snapshot, 2);
        assert!(fresh > first);
        let (routed, local) = stream.hit_point(fresh, point).unwrap();
        assert_eq!(routed.client, member.snapshot.client);
        assert_eq!([local.x, local.y], point);
        assert_eq!(stream.pointer(fresh, point).unwrap().0.id, target.id());

        // A changed recipient state supersedes the earlier geometry change.
        // SAFETY: disable our own private fixture, without changing focus.
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(root.hwnd, false);
        }
        native_test_desktop::state_change_marker(&tracker, &marker_target);
        assert!(!snapshot().enabled);
        assert_eq!(
            control_error_code(&stream.hit_point(first, point).unwrap_err()),
            ErrorCode::InvalidRequest
        );
        stream.observe(&[]).unwrap();
        for id in [first, fresh] {
            assert_eq!(
                control_error_code(&stream.hit_point(id, point).unwrap_err()),
                ErrorCode::InvalidRequest
            );
        }
        assert_eq!(root.state.presses.get(), 0);
    });
}

#[test]
fn held_landing_survives_activation_but_not_a_move_disable_or_new_layout() {
    use crate::window_stream::same_landing;
    native_test_desktop::run(|| {
        let tracker = WindowTracker::new().unwrap();
        let window = Window::root();
        let tracked = tracker.track(window.hwnd).unwrap();
        let mut old = tracked.snapshot().unwrap();
        old.visible = true;
        old.enabled = true;
        old.foreground = false;
        let mut live = old.clone();
        assert!(super::super::caption_press_matches(&old, &live, true));
        assert!(!super::super::caption_press_matches(&old, &live, false));
        live.input_revision += 1;
        assert!(!super::super::caption_press_matches(&old, &live, true));
        live.foreground = true;
        assert!(super::super::caption_press_matches(&old, &live, true));
        assert!(same_landing(&old, &live));
        live.enabled = false;
        assert!(!super::super::caption_press_matches(&old, &live, true));
        assert!(!same_landing(&old, &live));
        live.enabled = true;
        live.position_revision += 1;
        assert!(!same_landing(&old, &live));
        live.position_revision = old.position_revision;
        live.layout_revision += 1;
        assert!(!same_landing(&old, &live));
    });
}
