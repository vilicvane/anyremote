use anyremote_mac_link::{
    client::Client,
    framing,
    identity::{self, Identity},
    transport,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn mutual_tls_control_roundtrip_and_disconnect() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("pair");
        identity::generate(&directory).unwrap();
        assert!(identity::generate(&directory).is_err());
        let server = Identity::load(&directory.join("server.json")).unwrap();
        let client = Identity::load(&directory.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(
            server.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut receive) = connection.accept_bi().await.unwrap();
            assert_eq!(
                framing::read_json(&mut receive).await.unwrap()["version"],
                1
            );
            framing::write_json(&mut send, &json!({"event":"link_ready"}))
                .await
                .unwrap();
            let request = framing::read_json(&mut receive).await.unwrap();
            assert_eq!(request["op"], "claim");
            framing::write_json(
                &mut send,
                &json!({"id":request["id"],"ok":true,"result":{"epoch":7,"control_generation":2}}),
            )
            .await
            .unwrap();
            connection.closed().await;
        });
        let mut connection = Client::connect(address, &client, Arc::new(|| {}))
            .await
            .unwrap();
        assert_eq!(
            connection.events.recv().await.unwrap()["event"],
            "link_ready"
        );
        connection
            .send(json!({"id":1,"op":"claim","control_generation":2}))
            .unwrap();
        assert_eq!(
            connection.events.recv().await.unwrap()["result"]["epoch"],
            7
        );
        connection.close();
        task.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unrelated_authority_is_rejected() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temporary = tempfile::tempdir().unwrap();
        let trusted = temporary.path().join("trusted");
        let other = temporary.path().join("other");
        identity::generate(&trusted).unwrap();
        identity::generate(&other).unwrap();
        let server = Identity::load(&trusted.join("server.json")).unwrap();
        let client = Identity::load(&other.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(
            server.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let task = tokio::spawn(async move {
            assert!(endpoint.accept().await.unwrap().await.is_err());
        });
        assert!(transport::connect(address, &client).await.is_err());
        task.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn clock_bounds_cover_asymmetric_paths_without_assuming_synchronized_origins() {
    // Server origin is 1000 ns ahead; uplink 20, processing 5, downlink 80.
    let sample = transport::ClockSample::new(100, 1120, 1125, 205).unwrap();
    assert_eq!(sample.rtt_ns, 100);
    assert_eq!(
        (sample.offset_lower_ns, sample.offset_upper_ns),
        (920, 1020)
    );
    assert!(sample.offset_lower_ns <= 1000 && sample.offset_upper_ns >= 1000);
    let negative = transport::ClockSample::new(2000, 1020, 1025, 2105).unwrap();
    assert_eq!(
        (negative.offset_lower_ns, negative.offset_upper_ns),
        (-1080, -980)
    );
    assert!(transport::ClockSample::new(100, 30, 20, 105).is_err());
    assert!(transport::ClockSample::new(100, 20, 30, 105).is_err());
    assert!(transport::ClockSample::new(100, 20, 30, 99).is_err());
}

#[tokio::test]
async fn concurrent_media_completion_never_republishes_a_late_older_frame() {
    use tokio::sync::oneshot;
    tokio::time::timeout(Duration::from_secs(10), async {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("pair");
        identity::generate(&directory).unwrap();
        let server = Identity::load(&directory.join("server.json")).unwrap();
        let client_identity = Identity::load(&directory.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(server.server_config().unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        let (release_old, old_allowed) = oneshot::channel();
        let (old_complete, completed_old) = oneshot::channel();
        let task = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut receive) = connection.accept_bi().await.unwrap();
            framing::read_json(&mut receive).await.unwrap();
            framing::write_json(&mut send, &json!({"event":"link_ready"})).await.unwrap();
            let make_frame = |seq| framing::Frame {
                meta: json!({"type":"frame","codec":"jpeg","seq":seq,"mapping_id":1,"width":1,"height":1}),
                payload: vec![0xff,0xd8,0xff,0xd9],
            };
            let mut old_bytes = Vec::new();
            framing::write_frame(&mut old_bytes, &make_frame(1)).await.unwrap();
            let mut old = connection.open_uni().await.unwrap();
            old.write_all(&old_bytes[..1]).await.unwrap();
            let mut newer = connection.open_uni().await.unwrap();
            framing::write_frame(&mut newer, &make_frame(2)).await.unwrap();
            newer.finish().unwrap();
            old_allowed.await.unwrap();
            old.write_all(&old_bytes[1..]).await.unwrap();
            old.finish().unwrap();
            old.stopped().await.unwrap();
            old_complete.send(()).unwrap();
            connection.closed().await;
        });
        let mut client = Client::connect(address, &client_identity, Arc::new(|| {})).await.unwrap();
        client.frames.changed().await.unwrap();
        let newest = client.frames.borrow_and_update().clone().unwrap();
        assert_eq!(newest.meta["seq"], 2); // Stream 1 did not block stream 2.
        assert!(newest.meta["transport"]["client_first_byte_ns"].as_u64().unwrap() <= newest.meta["transport"]["client_complete_ns"].as_u64().unwrap());
        release_old.send(()).unwrap();
        completed_old.await.unwrap();
        // Old frame completion is signalled by its count, never by a new watch value.
        while client.received_frame_count() < 2 { tokio::task::yield_now().await; }
        assert!(!client.frames.has_changed().unwrap());
        assert_eq!(client.frames.borrow().as_ref().unwrap().meta["seq"], 2);
        client.close();
        task.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn mismatched_ping_echo_never_produces_clock_bounds() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("pair");
        identity::generate(&directory).unwrap();
        let server = Identity::load(&directory.join("server.json")).unwrap();
        let client_identity = Identity::load(&directory.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(server.server_config().unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut receive) = connection.accept_bi().await.unwrap();
            framing::read_json(&mut receive).await.unwrap();
            framing::write_json(&mut send, &json!({"event":"link_ready"})).await.unwrap();
            let ping = framing::read_json(&mut receive).await.unwrap();
            let sent = ping["client_send_ns"].as_u64().unwrap();
            framing::write_json(&mut send, &json!({"id":ping["id"],"ok":true,"result":{"type":"pong","client_send_ns":sent+1,"server_receive_ns":20,"server_send_ns":21,"clock_sample":{"rtt_ns":0}}})).await.unwrap();
            connection.closed().await;
        });
        let mut client = Client::connect(address, &client_identity, Arc::new(|| {})).await.unwrap();
        client.ping(1).unwrap();
        while let Some(event) = client.events.recv().await {
            if event["id"] == 1 {
                assert!(event["result"]["clock_sample"].is_null());
                assert!(event["result"]["clock_sample_error"].as_str().unwrap().contains("echo"));
                break;
            }
        }
        client.close();
        task.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn last_truncated_media_frame_notifies_client_without_a_following_frame() {
    use tokio::io::AsyncWriteExt;
    for valid_header in [true, false] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let temporary = tempfile::tempdir().unwrap();
            let directory = temporary.path().join("pair");
            identity::generate(&directory).unwrap();
            let server = Identity::load(&directory.join("server.json")).unwrap();
            let client_identity = Identity::load(&directory.join("client.json")).unwrap();
            let endpoint = quinn::Endpoint::server(server.server_config().unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
            let address = endpoint.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, mut receive) = connection.accept_bi().await.unwrap();
                framing::read_json(&mut receive).await.unwrap();
                framing::write_json(&mut send, &json!({"event":"link_ready"})).await.unwrap();
                let mut media = connection.open_uni().await.unwrap();
                if valid_header {
                    let meta = serde_json::to_vec(&json!({"type":"frame","codec":"h264","seq":17,"mapping_id":1,
                        "generation":7,"width":48,"height":48,"coded_width":48,"coded_height":48,
                        "codec_generation":3,"codec_sequence":1,"is_keyframe":true,"frame_rate":[30,1],
                        "pts_100ns":0,"duration_100ns":333333})).unwrap();
                    media.write_u32(meta.len() as u32).await.unwrap();
                    media.write_all(&meta).await.unwrap();
                    media.write_u32(32).await.unwrap();
                }
                media.write_all(&[0]).await.unwrap();
                media.finish().unwrap(); // Truncated payload or header, then idle.
                connection.closed().await;
            });
            let mut client = Client::connect(address, &client_identity, Arc::new(|| {})).await.unwrap();
            loop {
                let loss = client.events.recv().await.unwrap();
                if loss["event"] == "media_loss" {
                    assert_eq!(loss["source"], "client_receive");
                    assert_eq!(loss["lost_count"], 1);
                    if valid_header {
                        assert_eq!(loss["seq"], 17);
                        assert_eq!(loss["codec"], "h264");
                        assert_eq!(loss["generation"], 7);
                    } else {
                        assert!(loss["seq"].is_null());
                        assert!(loss["codec"].is_null());
                    }
                    break;
                }
            }
            assert_eq!(client.received_frame_count(), 0);
            assert!(client.frames.borrow().is_none());
            client.close();
            task.await.unwrap();
        }).await.unwrap();
    }
}
