use super::*;
use crate::identity;
use tokio::io::AsyncReadExt;

fn frame(seq: u64, bytes: usize) -> framing::Frame {
    let mut payload = if seq == 1 {
        vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65]
    } else {
        vec![0, 0, 0, 1, 0x41]
    };
    payload.resize(bytes, 0x55);
    framing::Frame {
        meta: json!({"type":"frame","codec":"h264","seq":seq,"generation":7,"mapping_id":1,
            "width":48,"height":48,"coded_width":48,"coded_height":48,
            "codec_generation":3,"codec_sequence":seq,"is_keyframe":seq == 1,"frame_rate":[30,1],
            "pts_100ns":(seq - 1) * 333333,"duration_100ns":333333}),
        payload,
    }
}

/// A blocked large AU must retain its credit despite a newer tiny P frame;
/// control stays responsive, then both AU identities arrive in source order.
#[tokio::test]
async fn h264_waits_for_ack_before_next_au_and_keeps_control_independent() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("pair");
        identity::generate(&directory).unwrap();
        let server = Identity::load(&directory.join("server.json")).unwrap();
        let client_identity = Identity::load(&directory.join("client.json")).unwrap();
        let endpoint = quinn::Endpoint::server(
            server.server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let (host_control, mut native_control) = UnixStream::pair().unwrap();
        let (host_frames, mut native_frames) = UnixStream::pair().unwrap();
        let address = endpoint.local_addr().unwrap();
        let session = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, recv) = connection.accept_bi().await.unwrap();
            let mut recv = BufReader::new(recv);
            framing::read_json(&mut recv).await.unwrap();
            framing::write_json(&mut send, &json!({"event":"link_ready"}))
                .await
                .unwrap();
            let _ = forward(connection, recv, send, host_control, host_frames, None).await;
        });
        let (_endpoint, connection) = transport::connect(address, &client_identity).await.unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        framing::write_json(&mut send, &json!({"type":"hello"}))
            .await
            .unwrap();
        assert_eq!(
            framing::read_json(&mut recv).await.unwrap()["event"],
            "link_ready"
        );

        // Larger than the configured receive window, so transport receipt is
        // impossible until this test explicitly starts draining the stream.
        framing::write_frame(&mut native_frames, &frame(1, 5 * 1024 * 1024))
            .await
            .unwrap();
        let mut first = connection.accept_uni().await.unwrap();
        framing::write_frame(&mut native_frames, &frame(2, 128))
            .await
            .unwrap();
        framing::write_json(&mut send, &json!({"id":1,"op":"ping","client_send_ns":0}))
            .await
            .unwrap();
        assert_eq!(
            framing::read_json(&mut recv).await.unwrap()["result"]["type"],
            "pong"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(75), connection.accept_uni())
                .await
                .is_err()
        );
        let mut byte = [0];
        assert_eq!(
            native_control.try_read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        assert_eq!(
            framing::read_frame(&mut first).await.unwrap().meta["seq"],
            1
        );
        assert_eq!(first.read(&mut byte).await.unwrap(), None);
        let receipt = framing::read_json(&mut native_control).await.unwrap();
        assert_eq!(receipt["type"], "video_delivery");
        assert_eq!(receipt["seq"], 1);
        assert_eq!(receipt["codec_generation"], 3);
        assert_eq!(receipt["codec_sequence"], 1);
        assert_eq!(receipt["delivered"], true);
        let mut second = connection.accept_uni().await.unwrap();
        assert_eq!(
            framing::read_frame(&mut second).await.unwrap().meta["seq"],
            2
        );
        assert_eq!(second.read(&mut byte).await.unwrap(), None);
        let receipt = framing::read_json(&mut native_control).await.unwrap();
        assert_eq!(receipt["seq"], 2);
        assert_eq!(receipt["codec_sequence"], 2);
        assert_eq!(receipt["delivered"], true);
        connection.close(0u32.into(), b"test complete");
        session.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn remote_delivery_cannot_forge_native_encoder_credit() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (host_native, mut native) = UnixStream::pair().unwrap();
        let (_read, write) = host_native.into_split();
        let (incoming, inbox) = mpsc::channel(4);
        let (outgoing, mut replies) = mpsc::channel(4);
        let coordinator = tokio::spawn(control_loop(inbox, outgoing, write, None));
        for value in [
            json!({"id":1,"op":"video_delivery","seq":1,"delivered":true}),
            json!({"id":2,"op":"status","type":"video_delivery","seq":1,"delivered":true}),
        ] {
            incoming.send((Lane::Remote, value.clone())).await.unwrap();
            let rejected = replies.recv().await.unwrap();
            assert_eq!(rejected["id"], value["id"]);
            assert_eq!(rejected["ok"], false);
            assert!(rejected["error"].as_str().unwrap().contains("reserved"));
        }
        let mut byte = [0];
        assert_eq!(
            native.try_read(&mut byte).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // Only a message tagged by the local task, independent of JSON fields,
        // can enter the native transport-credit lane.
        let receipt = json!({"type":"video_delivery","seq":7,"codec_generation":3,
            "codec_sequence":4,"delivered":false,"reason":"test transport failure"});
        incoming
            .send((Lane::Delivery, receipt.clone()))
            .await
            .unwrap();
        assert_eq!(framing::read_json(&mut native).await.unwrap(), receipt);
        incoming
            .send((Lane::Remote, json!({"id":3,"op":"status"})))
            .await
            .unwrap();
        assert_eq!(
            framing::read_json(&mut native).await.unwrap()["op"],
            "status"
        );
        coordinator.abort();
        assert!(coordinator.await.unwrap_err().is_cancelled());
        assert_eq!(native.read(&mut byte).await.unwrap(), 0);
    })
    .await
    .unwrap();
}
