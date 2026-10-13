use anyremote_mac_link::framing::{self, Frame};
use serde_json::json;
use tokio::io::{AsyncWriteExt, BufReader};

fn frame() -> Frame {
    Frame {
        meta: json!({"type":"frame","seq":1,"mapping_id":2,"width":700,"height":508,"source_rect":[-990,488,700,508],"scale_factor":1}),
        jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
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
        assert_eq!(result.jpeg, expected.jpeg);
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
            .contains("JPEG length")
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
