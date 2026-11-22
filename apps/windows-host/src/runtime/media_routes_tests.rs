use super::*;
use anyremote_session::media::{VideoHeader, ViewMapping};

fn frame(attachment: u64) -> (ServerEvent, VideoFrame) {
    // Synthetic bytes exercise routing/credit, not capture or codec acceptance.
    let mapping = ViewMapping::Desktop {
        display_id: attachment,
        revision: 1,
        bounds: [0, 0, 16, 16],
        dpi: 96,
    };
    (
        ServerEvent::Mapping {
            attachment,
            mapping_id: 1,
            mapping: mapping.clone(),
            size: [16, 16],
        },
        VideoFrame {
            header: VideoHeader {
                attachment,
                mapping_id: 1,
                mapping,
                stream_id: attachment,
                generation: 1,
                sequence: 1,
                size: [16, 16],
                frame_rate: [60, 1],
                timestamp_100ns: 0,
                capture_timestamp_100ns: 0,
                duration_100ns: 1,
                keyframe: true,
            },
            h264: vec![attachment as u8],
            alpha: None,
        },
    )
}

#[test]
fn fixed_slots_keep_independent_frames_and_fair_bounded_delivery() {
    let first = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
    let mut routes = Routes::new(first.clone(), true, false, 0);
    for _ in 1..MAX_VIEWS {
        routes.add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
    }
    for id in 1..=4 {
        let worker = routes.acquire().unwrap();
        routes.bind(id, &worker).unwrap();
        let (mapping, frame) = frame(id);
        routes.queue(1, mapping, frame).unwrap();
    }
    assert!(routes.acquire().is_err());
    assert!(!Rc::ptr_eq(
        &routes.worker(1).unwrap(),
        &routes.worker(2).unwrap()
    ));
    let (mapping, duplicate) = frame(1);
    assert!(routes.queue(1, mapping, duplicate).is_err());
    let (events, mut event_rx) = mpsc::channel(8);
    let (media, mut media_rx) = mpsc::channel(1);
    let clients = HashMap::from([(
        1,
        Client {
            events,
            media,
            audio: mpsc::channel(4).0,
            microphone: tokio::sync::watch::channel(None).0,
            cancellation: Cancellation::new().unwrap(),
        },
    )]);
    let mut ids = Vec::new();
    for _ in 0..4 {
        assert!(routes.flush(&clients).is_empty());
        // Unrelated wakes while this connection is backpressured must not
        // change which attachment receives the next available video credit.
        for _ in 0..3 {
            assert!(routes.flush(&clients).is_empty());
        }
        let actual = media_rx.try_recv().unwrap();
        let Outbound::Control(ServerEvent::Mapping { attachment, .. }) =
            event_rx.try_recv().unwrap()
        else {
            panic!("missing exact frame mapping")
        };
        assert_eq!(attachment, actual.header.attachment);
        assert_eq!(actual.h264, vec![attachment as u8]);
        ids.push(attachment);
    }
    assert_eq!(ids, [1, 2, 3, 4]);
    let (mapping, picture) = frame(2);
    routes.queue(1, mapping, picture).unwrap();
    routes.retire(2);
    assert!(routes.flush(&clients).is_empty());
    assert!(
        media_rx.try_recv().is_err(),
        "retired pending pixels must not publish"
    );
    let reused = routes.acquire().unwrap();
    routes.bind(5, &reused).unwrap();
    assert!(routes.worker(2).is_none());
    routes.shutdown();
}
