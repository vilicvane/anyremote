use anyremote_mac_link::framing::{self, Frame};
use serde_json::json;
use tokio::io::{AsyncWriteExt, BufReader};

fn frame() -> Frame {
    Frame {
        meta: json!({"type":"frame","codec":"jpeg","seq":1,"mapping_id":2,"width":700,"height":508,"source_rect":[-990,488,700,508],"scale_factor":1}),
        payload: vec![0xff, 0xd8, 0xff, 0xd9],
    }
}

#[tokio::test]
async fn fragmented_binary_records_preserve_geometry_and_boundaries() {
    let expected = frame();
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &expected).await.unwrap();
    framing::write_frame(&mut bytes, &expected).await.unwrap();
    let (mut writer, reader) = tokio::io::duplex(7);
    let sender = tokio::spawn(async move {
        for chunk in bytes.chunks(3) {
            writer.write_all(chunk).await.unwrap();
        }
    });
    let mut reader = BufReader::new(reader);
    for _ in 0..2 {
        let result = framing::read_frame(&mut reader).await.unwrap();
        assert_eq!(result.meta, expected.meta);
        assert_eq!(result.payload, expected.payload);
    }
    sender.await.unwrap();
    assert!(framing::read_frame(&mut reader).await.is_err());
}

#[tokio::test]
async fn lengths_are_rejected_before_waiting_for_advertised_payload() {
    let bytes = (u32::MAX).to_be_bytes();
    assert!(
        framing::read_frame(&mut bytes.as_slice())
            .await
            .unwrap_err()
            .to_string()
            .contains("metadata length")
    );
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &frame()).await.unwrap();
    let meta_length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    bytes[4 + meta_length..8 + meta_length].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(
        framing::read_frame(&mut bytes.as_slice())
            .await
            .unwrap_err()
            .to_string()
            .contains("payload length")
    );
}

#[tokio::test]
async fn json_requires_complete_bounded_object_and_preserves_utf16_text() {
    let request = json!({"id":1,"op":"text","text":"中文 🦀","epoch":42});
    let mut bytes = Vec::new();
    framing::write_json(&mut bytes, &request).await.unwrap();
    assert_eq!(
        framing::read_json(&mut bytes.as_slice()).await.unwrap(),
        request
    );
    bytes.pop();
    assert!(framing::read_json(&mut bytes.as_slice()).await.is_err());
    assert!(framing::read_json(&mut b"[]\n".as_slice()).await.is_err());
    let mut oversized = vec![b' '; framing::MAX_JSON + 1];
    oversized.push(b'\n');
    assert!(
        framing::read_json(&mut oversized.as_slice())
            .await
            .unwrap_err()
            .to_string()
            .contains("64 KiB")
    );
}

fn h264() -> Frame {
    Frame {
        meta: json!({"type":"frame","codec":"h264","seq":7,"mapping_id":2,"width":700,"height":508,"coded_width":704,"coded_height":512,"codec_generation":1,"codec_sequence":1,"is_keyframe":true,"frame_rate":[60,1],"pts_100ns":0,"duration_100ns":166666}),
        // Minimal test NAL payloads validate transport framing, not decoding.
        payload: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, 1],
    }
}

#[tokio::test]
async fn h264_annex_b_roundtrip_and_small_visible_padding() {
    let mut expected = h264();
    expected.meta["width"] = json!(1);
    expected.meta["height"] = json!(17);
    expected.meta["coded_width"] = json!(48);
    expected.meta["coded_height"] = json!(48);
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &expected).await.unwrap();
    let (received, timing) = framing::read_frame_timed(&mut bytes.as_slice())
        .await
        .unwrap();
    assert_eq!(received.codec(), "h264");
    assert_eq!(received.meta, expected.meta);
    assert_eq!(received.payload, expected.payload);
    assert!(timing.complete_ns >= timing.first_byte_ns);
}

#[tokio::test]
async fn codec_metadata_and_random_access_requirements_are_rejected() {
    for (field, value) in [
        ("codec", json!("hevc")),
        ("seq", json!(0)),
        ("mapping_id", json!(0)),
        ("codec_generation", json!(0)),
        ("codec_sequence", json!(0)),
        ("is_keyframe", json!(false)),
        ("coded_width", json!(700)),
        ("coded_height", json!(528)),
        ("frame_rate", json!(60)),
        ("frame_rate", json!([60, 0])),
        ("frame_rate", json!([241, 1])),
        ("pts_100ns", json!(-1)),
        ("duration_100ns", json!(0)),
    ] {
        let mut invalid = h264();
        invalid.meta[field] = value;
        assert!(
            framing::write_frame(&mut Vec::new(), &invalid)
                .await
                .is_err(),
            "accepted invalid {field}"
        );
    }
    for payload in [
        vec![0, 0, 0, 2, 0x65, 1],                   // AVCC length is not Annex B.
        vec![0, 0, 0, 1, 0x65, 1],                   // IDR missing SPS/PPS.
        vec![0, 0, 0, 1, 0xe5, 1],                   // forbidden_zero_bit.
        vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1], // No picture.
        vec![0, 0, 1],                               // Empty NAL.
    ] {
        let mut invalid = h264();
        invalid.payload = payload;
        assert!(
            framing::write_frame(&mut Vec::new(), &invalid)
                .await
                .is_err()
        );
    }
    let mut inter = h264();
    inter.meta["is_keyframe"] = json!(false);
    inter.meta["codec_sequence"] = json!(2);
    inter.payload = vec![0, 0, 0, 1, 0x41, 1];
    framing::write_frame(&mut Vec::new(), &inter).await.unwrap();
}

#[tokio::test]
async fn only_the_frozen_jpeg_encoding_tag_is_accepted_without_codec() {
    let mut legacy = frame();
    legacy.meta.as_object_mut().unwrap().remove("codec");
    assert!(
        framing::write_frame(&mut Vec::new(), &legacy)
            .await
            .is_err()
    );
    legacy.meta["encoding"] = json!("experimental_full_frame_jpeg_quality_0.8");
    let mut bytes = Vec::new();
    framing::write_frame(&mut bytes, &legacy).await.unwrap();
    assert_eq!(
        framing::read_frame(&mut bytes.as_slice())
            .await
            .unwrap()
            .codec(),
        "jpeg"
    );
}
