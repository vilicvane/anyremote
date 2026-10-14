use super::*;

async fn pair(
    video: bool,
) -> (
    Client,
    quinn::Endpoint,
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
) {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("pair");
    crate::identity::generate(&directory).unwrap();
    let server = Identity::load(&directory.join("server.json")).unwrap();
    let identity = Identity::load(&directory.join("client.json")).unwrap();
    let endpoint = quinn::Endpoint::server(
        server.server_config().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let address = endpoint.local_addr().unwrap();
    let connect = tokio::spawn(async move {
        if video {
            Client::connect_video(address, &identity, Arc::new(|| {}))
                .await
                .unwrap()
        } else {
            Client::connect(address, &identity, Arc::new(|| {}))
                .await
                .unwrap()
        }
    });
    let connection = endpoint.accept().await.unwrap().await.unwrap();
    let (mut send, mut recv) = connection.accept_bi().await.unwrap();
    framing::read_json(&mut recv).await.unwrap();
    framing::write_json(&mut send, &json!({"event":"link_ready"}))
        .await
        .unwrap();
    (connect.await.unwrap(), endpoint, connection, send, recv)
}

fn frame(sequence: u64, idr: bool) -> Frame {
    Frame {
        meta: json!({"type":"frame","codec":"h264","seq":sequence,"mapping_id":1,
            "width":64,"height":64,"coded_width":64,"coded_height":64,
            "generation":1,"codec_generation":1,"codec_sequence":sequence,
            "is_keyframe":idr,"frame_rate":[60,1],"pts_100ns":sequence*166667,
            "duration_100ns":166667,"pid":1,"window_id":1}),
        payload: if idr {
            vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1]
        } else {
            vec![0, 0, 1, 0x41, 1]
        },
    }
}

async fn send_frame(connection: &quinn::Connection, sequence: u64, idr: bool) {
    let mut stream = connection.open_uni().await.unwrap();
    framing::write_frame(&mut stream, &frame(sequence, idr))
        .await
        .unwrap();
    stream.finish().unwrap();
}

async fn received(client: &Client, count: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.received_frame_count() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn video_au_burst_waits_for_slow_first_au_and_preserves_idr() {
    let (client, _endpoint, server, _send, _recv) = pair(true).await;
    let queue = client.video_queue.as_ref().unwrap();
    queue.allow_generation(1);
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &frame(1, true))
        .await
        .unwrap();
    let mut first = server.open_uni().await.unwrap();
    first.write_all(&bytes[..bytes.len() - 1]).await.unwrap();
    send_frame(&server, 2, false).await;
    send_frame(&server, 3, false).await;
    // A healthy slow H264 AU must survive the old JPEG 500 ms budget, and
    // later complete P frames may not leapfrog its reference IDR.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(client.received_frame_count(), 0);
    first.write_all(&bytes[bytes.len() - 1..]).await.unwrap();
    first.finish().unwrap();
    received(&client, 3).await;
    for sequence in 1..=3 {
        let next = queue.next().unwrap();
        assert_eq!(next.frame.meta["codec_sequence"], sequence);
        assert_eq!(next.reset_decoder, sequence == 1);
    }
    assert!(!queue.needs_keyframe());
    assert!(!client.frames.has_changed().unwrap());
    send_frame(&server, 1, true).await;
    send_frame(&server, 4, false).await;
    received(&client, 5).await;
    let next = queue.next().unwrap();
    assert_eq!(next.frame.meta["codec_sequence"], 4);
    assert!(!next.reset_decoder);
    assert!(!queue.needs_keyframe());
}

#[tokio::test]
async fn truncated_au_reports_loss_and_recovery_idr_is_not_swallowed() {
    for known_header in [true, false] {
        for decode_started in [true, false] {
            late_local_loss_preserves_idr(known_header, decode_started).await;
        }
    }
}

async fn late_local_loss_preserves_idr(known_header: bool, decode_started: bool) {
    let (mut client, _endpoint, server, _send, _recv) = pair(true).await;
    let queue = client.video_queue.as_ref().unwrap().clone();
    queue.allow_generation(1);
    send_frame(&server, 1, true).await;
    received(&client, 1).await;
    let initial = queue.next().unwrap();
    assert!(queue.decoded(initial.revision, true, &initial.frame.meta, || {}));

    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &frame(2, false))
        .await
        .unwrap();
    let mut partial = server.open_uni().await.unwrap();
    let length = if known_header { bytes.len() - 1 } else { 2 };
    partial.write_all(&bytes[..length]).await.unwrap();
    partial.finish().unwrap();
    send_frame(&server, 3, false).await;
    send_frame(&server, 4, true).await;
    received(&client, 3).await;
    // Leave the IDR queued, or simulate its decode already being in progress,
    // before delivering the delayed local loss to the same queue UI handler.
    let started = decode_started.then(|| queue.next().unwrap());
    let loss = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = client.events.recv().await.unwrap();
            if event["event"] == "media_loss" {
                break event;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(loss["source"], LOCAL_APPLIED_MEDIA_LOSS_SOURCE);
    if known_header {
        assert_eq!(loss["codec_sequence"], 2);
        assert_eq!(loss["codec"], "h264");
    } else {
        assert!(loss["seq"].is_null());
        assert!(loss["codec"].is_null());
    }
    assert!(queue.media_loss(&loss, |_| panic!("local loss was reapplied")));
    let recovered = started.unwrap_or_else(|| queue.next().unwrap());
    assert_eq!(recovered.frame.meta["codec_sequence"], 4);
    assert!(recovered.reset_decoder);
    assert!(recovered.revision > initial.revision);
    assert!(queue.decoded(recovered.revision, true, &recovered.frame.meta, || {}));
    assert!(!queue.needs_keyframe());
    // If the UI is delayed until after presentation, even an unknown-header
    // local loss may not restart the already-completed recovery budget.
    assert!(!queue.media_loss(&loss, |_| panic!("local loss was reapplied")));
    assert!(queue.is_current(recovered.revision));
}

#[tokio::test]
async fn peer_cannot_claim_a_loss_was_already_applied_by_the_local_receiver() {
    let (mut client, _endpoint, server, mut control, _recv) = pair(true).await;
    let queue = client.video_queue.as_ref().unwrap().clone();
    queue.allow_generation(1);
    send_frame(&server, 1, true).await;
    received(&client, 1).await;
    let initial = queue.next().unwrap();
    assert!(queue.decoded(initial.revision, true, &initial.frame.meta, || {}));
    framing::write_json(
        &mut control,
        &json!({"event":"media_loss",
        "source":LOCAL_APPLIED_MEDIA_LOSS_SOURCE,"seq":null,"codec":null}),
    )
    .await
    .unwrap();
    let loss = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = client.events.recv().await.unwrap();
            if event["event"] == "media_loss" {
                break event;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(loss["source"], "remote_control");
    assert!(queue.media_loss(&loss, |_| false));
    assert!(!queue.is_current(initial.revision));
    assert!(queue.needs_keyframe());
}

#[tokio::test]
async fn latest_measurement_has_no_fifo_and_accepts_slow_h264_record() {
    let (mut client, _endpoint, server, _send, _recv) = pair(false).await;
    assert!(client.video_queue.is_none());
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &frame(1, true))
        .await
        .unwrap();
    let mut slow = server.open_uni().await.unwrap();
    slow.write_all(&bytes[..bytes.len() - 1]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    slow.write_all(&bytes[bytes.len() - 1..]).await.unwrap();
    slow.finish().unwrap();
    received(&client, 1).await;
    for sequence in 2..=10 {
        send_frame(&server, sequence, false).await;
    }
    received(&client, 10).await;
    assert_eq!(
        client.frames.borrow_and_update().as_ref().unwrap().meta["seq"],
        10
    );
    assert!(!client.is_closed());
}
