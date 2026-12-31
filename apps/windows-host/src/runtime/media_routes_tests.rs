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
            root_drag: None,
            root_resize: None,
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
                codec: anyremote_session::media::VideoCodec::H264,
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
    for id in 1..=(MAX_VIEWS as u64) {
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
    let (events, mut event_rx) = mpsc::channel(MAX_VIEWS + 4);
    let (media, mut media_rx) = mpsc::channel(1);
    let clients = HashMap::from([(
        1,
        Client {
            peer: String::new(),
            events: events.into(),
            media,
            persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            audio: crate::audio::DirectAudioTx::from_channel(mpsc::channel(4).0),
            microphone: tokio::sync::watch::channel(None).0,
            cancellation: Cancellation::new().unwrap(),
            telemetry: None,
        },
    )]);
    let mut ids = Vec::new();
    for _ in 0..MAX_VIEWS {
        assert!(routes.flush(&clients, None).is_empty());
        // Unrelated wakes while this connection is backpressured must not
        // change which attachment receives the next available video credit.
        for _ in 0..3 {
            assert!(routes.flush(&clients, None).is_empty());
        }
        let VideoTx::Frame(actual) = media_rx.try_recv().unwrap() else {
            panic!("expected video frame");
        };
        assert!(!actual.high_priority);
        let Outbound::Control(ServerEvent::Mapping { attachment, .. }) =
            event_rx.try_recv().unwrap()
        else {
            panic!("missing exact frame mapping")
        };
        assert_eq!(attachment, actual.frame.header.attachment);
        assert_eq!(actual.frame.h264, vec![attachment as u8]);
        ids.push(attachment);
    }
    assert_eq!(ids, (1..=(MAX_VIEWS as u64)).collect::<Vec<_>>());
    let (mapping, picture) = frame(2);
    routes.queue(1, mapping, picture).unwrap();
    routes.retire(2);
    assert!(routes.flush(&clients, None).is_empty());
    assert!(
        media_rx.try_recv().is_err(),
        "retired pending pixels must not publish"
    );
    let reused = routes.acquire().unwrap();
    routes.bind((MAX_VIEWS as u64) + 1, &reused).unwrap();
    assert!(routes.worker(2).is_none());
    routes.shutdown();
}

#[test]
fn active_attachment_preempts_parked_attachments_under_backpressure() {
    let first = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
    let mut routes = Routes::new(first, true, false, 0);
    for _ in 1..3 {
        routes.add_test_worker(Rc::new(RefCell::new(MediaProcess::idle_test_worker())));
    }
    for id in 1..=3 {
        let worker = routes.acquire().unwrap();
        routes.bind(id, &worker).unwrap();
        let (mapping, picture) = frame(id);
        routes.queue(1, mapping, picture).unwrap();
    }
    let (events, mut event_rx) = mpsc::channel(8);
    let (media, mut media_rx) = mpsc::channel(1);
    let clients = HashMap::from([(
        1,
        Client {
            peer: String::new(),
            events: events.into(),
            media,
            persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            audio: crate::audio::DirectAudioTx::from_channel(mpsc::channel(4).0),
            microphone: tokio::sync::watch::channel(None).0,
            cancellation: Cancellation::new().unwrap(),
            telemetry: None,
        },
    )]);
    assert!(routes.flush(&clients, Some(3)).is_empty());
    let VideoTx::Frame(first_delivery) = media_rx.try_recv().unwrap() else {
        panic!("expected video frame");
    };
    assert_eq!(first_delivery.frame.header.attachment, 3);
    assert!(first_delivery.high_priority);
    assert!(matches!(
        event_rx.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Mapping { attachment: 3, .. })
    ));

    // Remaining parked views still drain fairly at background priority.
    let mut parked = Vec::new();
    for _ in 0..2 {
        assert!(routes.flush(&clients, Some(3)).is_empty());
        let VideoTx::Frame(delivery) = media_rx.try_recv().unwrap() else {
            panic!("expected video frame");
        };
        assert!(!delivery.high_priority);
        parked.push(delivery.frame.header.attachment);
        let _ = event_rx.try_recv().unwrap();
    }
    assert_eq!(parked, vec![1, 2]);
    routes.shutdown();
}

#[test]
fn capture_barrier_discards_only_route_held_pixels_and_returns_one_credit() {
    use crate::runtime::cleanup::tests::native_test_desktop;
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::capture_barrier_discards_only_route_held_pixels_and_returns_one_credit"
    )) {
        return;
    }
    verify_barrier(false);
}

#[test]
fn releasing_a_drag_discards_its_queued_picture_before_the_next_network_flush() {
    use crate::runtime::cleanup::tests::native_test_desktop;
    if native_test_desktop::isolated(concat!(
        module_path!(),
        "::releasing_a_drag_discards_its_queued_picture_before_the_next_network_flush"
    )) {
        return;
    }
    verify_barrier(true);
}

fn verify_barrier(drag: bool) {
    use windows::core::w;
    crate::runtime::cleanup::tests::native_test_desktop::run(move || {
        struct Hidden(HWND);
        impl Drop for Hidden {
            fn drop(&mut self) {
                // SAFETY: this thread's own hidden window, on its private desktop.
                unsafe { DestroyWindow(self.0).unwrap() };
            }
        }
        // SAFETY: hidden own-thread standard window on the private non-input
        // desktop. The test never captures pixels, activates or injects input.
        let window = Hidden(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("capture barrier fixture"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                90,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(window.0).unwrap();
        let worker = Rc::new(RefCell::new(MediaProcess::barrier_test_worker()));
        let other = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
        let mut routes = Routes::new(worker.clone(), true, false, 0);
        routes.add_test_worker(other.clone());
        routes.bind(1, &worker).unwrap();
        routes.bind(2, &other).unwrap();
        let mut stream = WindowStream::new(
            anyremote_session::Attachment {
                id: 1,
                connection_id: 1,
                target: ViewTarget::Window {
                    app_id: 1,
                    window_id: target.id().value(),
                },
            },
            &target,
            &[],
            worker.clone(),
            false,
        )
        .unwrap();
        let (events, mut event_rx) = mpsc::channel(8);
        if drag {
            let visual = crate::media_ipc::DragVisualSpec {
                detached: None,
                press: 27,
                hwnd: 141,
                pid: 17,
                thread_id: 31,
            };
            routes.drag_visual(1, &mut stream, Some(visual)).unwrap();
            assert_eq!(stream.drag_visual(), Some(visual));
        }
        let (media, mut media_rx) = mpsc::channel(1);
        // Already-enqueued network credit must remain untouched by the barrier.
        assert!(
            media
                .try_send(VideoTx::Frame(Box::new(VideoDelivery {
                    frame: frame(99).1,
                    high_priority: true,
                })))
                .is_ok()
        );
        let clients = HashMap::from([(
            1,
            Client {
                peer: String::new(),
                events: events.into(),
                media,
                persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                audio: crate::audio::DirectAudioTx::from_channel(mpsc::channel(4).0),
                microphone: tokio::sync::watch::channel(None).0,
                cancellation: Cancellation::new().unwrap(),
                telemetry: None,
            },
        )]);
        for id in [1, 2] {
            let (mapping, picture) = frame(id);
            routes.queue(1, mapping, picture).unwrap();
        }
        assert!(routes.flush(&clients, Some(1)).is_empty());
        assert!(event_rx.try_recv().is_err());
        assert!(stream.capture_ready());
        if drag {
            routes.drag_visual(1, &mut stream, None).unwrap();
            assert!(routes.slots[0].pending.is_none());
            assert!(routes.slots[1].pending.is_some());
            assert!(stream.drag_visual().is_none());
            // Removal doesn't establish a new viewport or change input mappings.
            assert!(stream.capture_ready());
        }
        assert_eq!(routes.viewport_barrier(1, &mut stream).unwrap(), 1);
        assert!(!stream.capture_ready());
        // Repeating a barrier without a held frame must not mint another credit.
        assert_eq!(routes.viewport_barrier(1, &mut stream).unwrap(), 1);
        assert!(Rc::ptr_eq(&routes.worker(1).unwrap(), &worker));
        assert!(
            clients[&1]
                .events
                .try_send(Outbound::Control(ServerEvent::WindowModeResult {
                    request_id: RequestId::new(1).unwrap(),
                    attachment: 1,
                    generation: 1,
                    mode: anyremote_session::WindowMode::Normal,
                }))
                .is_ok()
        );
        for _ in 0..3 {
            assert!(routes.flush(&clients, Some(1)).is_empty());
        }
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Outbound::Control(ServerEvent::WindowModeResult { .. })
        ));
        assert!(matches!(
            media_rx.try_recv().unwrap(),
            VideoTx::Frame(d) if d.frame.header.attachment == 99
        ));
        assert!(routes.flush(&clients, Some(1)).is_empty());
        assert!(matches!(
            media_rx.try_recv().unwrap(),
            VideoTx::Frame(d) if d.frame.header.attachment == 2
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Outbound::Control(ServerEvent::Mapping { attachment: 2, .. })
        ));
        assert!(event_rx.try_recv().is_err());
        assert!(media_rx.try_recv().is_err());

        // Observe the real child IPC's invalidation receipt, not a test-side
        // counter. Its successful Shutdown also requires exactly one false
        // Credit for attachment 1 and rejects duplicate/wrong-target credits.
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(
                worker.borrow_mut().take().unwrap(),
                Some(Output::Invalidated { attachment: 1, revision }) if revision >= 102
            ) {
                break;
            }
            assert!(
                Instant::now() < limit,
                "capture epoch never reached the worker"
            );
            std::thread::yield_now();
        }
        let (mut mapping, mut picture) = frame(1);
        if let ServerEvent::Mapping { mapping_id, .. } = &mut mapping {
            *mapping_id = 2;
        }
        picture.header.mapping_id = 2;
        picture.header.sequence = 2;
        routes.queue(1, mapping, picture).unwrap();
        assert!(routes.flush(&clients, Some(1)).is_empty());
        // Once in client.media, this frame owns the ordinary network ACK.
        // A further barrier must not issue a second false Credit for it.
        routes.viewport_barrier(1, &mut stream).unwrap();
        assert!(matches!(
            media_rx.try_recv().unwrap(),
            VideoTx::Frame(d) if d.frame.header.mapping_id == 2
        ));
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Outbound::Control(ServerEvent::Mapping {
                attachment: 1,
                mapping_id: 2,
                ..
            })
        ));
        drop(stream);
        worker.borrow_mut().shutdown().unwrap();
        other.borrow_mut().shutdown().unwrap();
    });
}

#[test]
fn steady_state_delta_frames_suppress_redundant_control_mapping_events() {
    let first = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
    let mut routes = Routes::new(first.clone(), true, false, 0);
    routes.bind(1, &first).unwrap();

    let (events, mut event_rx) = mpsc::channel(16);
    let (media, mut media_rx) = mpsc::channel(8);
    let clients = HashMap::from([(
        1,
        Client {
            peer: String::new(),
            events: events.into(),
            media,
            persistent_video: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            audio: crate::audio::DirectAudioTx::from_channel(mpsc::channel(4).0),
            microphone: tokio::sync::watch::channel(None).0,
            cancellation: Cancellation::new().unwrap(),
            telemetry: None,
        },
    )]);

    let make_window_frame = |mapping_id: u64,
                             seq: u64,
                             keyframe: bool,
                             ts: i64,
                             win_right: i32,
                             root_drag: Option<RequestId>| {
        let geometry = anyremote_session::Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, win_right, 100],
            client: [0, 0, win_right, 100],
            capture_origin: [0, 0],
        };
        let mapping = ViewMapping::Window {
            window_id: 7,
            geometry: geometry.clone(),
            surfaces: vec![anyremote_session::media::SurfaceMapping {
                window_id: 7,
                geometry,
                enabled: true,
                foreground: true,
                capture_timestamp_100ns: ts,
            }],
        };
        (
            ServerEvent::Mapping {
                root_drag,
                root_resize: None,
                attachment: 1,
                mapping_id,
                mapping: mapping.clone(),
                size: [win_right as u32, 100],
            },
            VideoFrame {
                header: VideoHeader {
                    attachment: 1,
                    mapping_id,
                    mapping,
                    stream_id: 1,
                    generation: 1,
                    sequence: seq,
                    size: [win_right as u32, 100],
                    frame_rate: [60, 1],
                    timestamp_100ns: ts,
                    capture_timestamp_100ns: ts,
                    duration_100ns: 166_667,
                    keyframe,
                    codec: anyremote_session::media::VideoCodec::H264,
                },
                h264: vec![seq as u8],
                alpha: None,
            },
        )
    };

    // 1. Initial keyframe always emits ServerEvent::Mapping.
    let (m1, f1) = make_window_frame(1, 1, true, 100, 200, None);
    routes.queue(1, m1, f1).unwrap();
    assert!(routes.flush(&clients, Some(1)).is_empty());
    assert!(matches!(
        media_rx.try_recv().unwrap(),
        VideoTx::Frame(d) if d.frame.header.mapping_id == 1
    ));
    assert!(matches!(
        event_rx.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Mapping { mapping_id: 1, .. })
    ));

    // 2. Steady-state delta with only timestamp & mapping_id advancing skips control JSON.
    let (m2, f2) = make_window_frame(2, 2, false, 200, 200, None);
    routes.queue(1, m2, f2).unwrap();
    assert!(routes.flush(&clients, Some(1)).is_empty());
    assert!(matches!(
        media_rx.try_recv().unwrap(),
        VideoTx::Frame(d) if d.frame.header.mapping_id == 2
    ));
    assert!(event_rx.try_recv().is_err());

    // 3. Delta carrying a root_drag mark ALWAYS emits control Mapping.
    let (m3, f3) = make_window_frame(3, 3, false, 300, 200, RequestId::new(42));
    routes.queue(1, m3, f3).unwrap();
    assert!(routes.flush(&clients, Some(1)).is_empty());
    assert!(matches!(
        media_rx.try_recv().unwrap(),
        VideoTx::Frame(d) if d.frame.header.mapping_id == 3
    ));
    assert!(matches!(
        event_rx.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Mapping {
            mapping_id: 3,
            root_drag: Some(_),
            ..
        })
    ));

    // 4. Delta with changed window geometry ALWAYS emits control Mapping.
    let (m4, f4) = make_window_frame(4, 4, false, 400, 240, None);
    routes.queue(1, m4, f4).unwrap();
    assert!(routes.flush(&clients, Some(1)).is_empty());
    assert!(matches!(
        media_rx.try_recv().unwrap(),
        VideoTx::Frame(d) if d.frame.header.mapping_id == 4
    ));
    assert!(matches!(
        event_rx.try_recv().unwrap(),
        Outbound::Control(ServerEvent::Mapping { mapping_id: 4, .. })
    ));

    routes.shutdown();
}

#[test]
fn acquire_skips_busy_teardown_slot_and_reclaims_exited_failed_slot() {
    let stalled = Rc::new(RefCell::new(MediaProcess::stall_config_test_worker()));
    let idle = Rc::new(RefCell::new(MediaProcess::idle_test_worker()));
    let mut routes = Routes::new(stalled.clone(), true, false, 0);
    routes.add_test_worker(idle.clone());

    // Simulate a retired slot whose WGC `Configure(None)` teardown is still in flight.
    routes.bind(1, &stalled).unwrap();
    stalled.borrow_mut().set_scene(None).unwrap();
    routes.retire(1);
    assert!(stalled.borrow().has_inflight_work());
    assert!(!idle.borrow().has_inflight_work());

    // The next attachment must skip the busy teardown slot and pick the idle worker.
    let picked = routes.acquire().unwrap();
    assert!(
        Rc::ptr_eq(&picked, &idle),
        "acquire must not reuse a slot still running Configure(None) teardown"
    );

    // Once a failed slot's process has exited, acquire reclaims it instead of leaking capacity.
    routes.slots[0].failed = true;
    let _ = stalled.borrow_mut().shutdown();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !stalled.borrow_mut().is_reclaimable_failed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(stalled.borrow_mut().is_reclaimable_failed());
    let picked_again = routes.acquire().unwrap();
    assert!(Rc::ptr_eq(&picked_again, &idle));
    assert_eq!(
        routes.slots.len(),
        1,
        "confirmed-exited failed slot should be reclaimed"
    );

    routes.shutdown();
}
