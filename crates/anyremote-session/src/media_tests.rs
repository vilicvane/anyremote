use super::*;

fn frame(alpha: Option<Vec<u8>>) -> VideoFrame {
    VideoFrame {
        header: VideoHeader {
            mapping: ViewMapping::Window {
                window_id: 2,
                geometry: Geometry {
                    position_revision: 1,
                    layout_revision: 2,
                    input_revision: 3,
                    window: [-50, -20, 50, 80],
                    client: [-45, -10, 45, 70],
                    capture_origin: [-50, -20],
                },
                surfaces: vec![SurfaceMapping {
                    window_id: 2,
                    geometry: Geometry {
                        position_revision: 1,
                        layout_revision: 2,
                        input_revision: 3,
                        window: [-50, -20, 50, 80],
                        client: [-45, -10, 45, 70],
                        capture_origin: [-50, -20],
                    },
                    enabled: true,
                    foreground: true,
                    capture_timestamp_100ns: 1,
                }],
            },
            attachment: 1,
            mapping_id: 3,
            stream_id: 4,
            generation: 5,
            sequence: 6,

            size: [100, 100],
            frame_rate: [60, 1],
            timestamp_100ns: 100,
            capture_timestamp_100ns: 90,
            duration_100ns: 10,
            keyframe: true,
            codec: VideoCodec::H264,
        },
        h264: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
        alpha,
    }
}

#[tokio::test]
async fn lossless_alpha_and_metadata_survive_fragmented_streams() {
    for alpha in [
        None,
        Some(vec![255; 10_000]),
        Some((0..10_000u32).map(|i| (i ^ (i >> 3)) as u8).collect()),
    ] {
        let original = frame(alpha);
        let expected = original.clone();
        let (mut writer, mut reader) = tokio::io::duplex(23);
        let task = tokio::spawn(async move {
            write_frame(&mut writer, &original).await.unwrap();
        });
        assert_eq!(read_frame(&mut reader).await.unwrap(), expected);
        task.await.unwrap();
    }
}

#[tokio::test]
async fn compression_is_bounded_and_corruption_never_becomes_opaque() {
    let original = frame(Some(vec![127; 10_000]));
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &original).await.unwrap();
    assert!(
        bytes.len() < 1000,
        "constant alpha should compress substantially"
    );
    assert_eq!(bytes[20], 2);
    for end in [0, 3, 20, bytes.len() - 1] {
        assert!(read_frame(&mut &bytes[..end]).await.is_err());
    }
    let mut corrupt = bytes.clone();
    corrupt[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(read_frame(&mut &corrupt[..]).await.is_err());
    let mut corrupt = bytes.clone();
    corrupt[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(read_frame(&mut &corrupt[..]).await.is_err());
    let mut corrupt = bytes.clone();
    corrupt[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(read_frame(&mut &corrupt[..]).await.is_err());
    let mut corrupt = bytes;
    corrupt[20] = 0;
    assert!(read_frame(&mut &corrupt[..]).await.is_err());
}

#[tokio::test]
async fn invalid_recovery_hints_timing_geometry_and_alpha_fail_before_writing() {
    let mut variants = Vec::new();
    let mut value = frame(None);
    value.header.keyframe = false;
    variants.push(value);
    let mut value = frame(None);
    value.header.duration_100ns = 0;
    variants.push(value);
    let mut value = frame(None);
    value.header.size = [16384, 16384];
    variants.push(value);
    let mut value = frame(None);
    value.header.attachment = 0;
    variants.push(value);
    let mut value = frame(None);
    let ViewMapping::Window { geometry, .. } = &mut value.header.mapping else {
        unreachable!()
    };
    geometry.client = [0, 0, 0, 0];
    variants.push(value);
    variants.push(frame(Some(vec![0; 10])));
    for value in variants {
        let mut bytes = Vec::new();
        assert!(write_frame(&mut bytes, &value).await.is_err());
        assert!(bytes.is_empty());
    }
}

#[tokio::test]
async fn framed_reader_consumes_exactly_one_picture() {
    let mut bytes = Vec::new();
    let first = frame(None);
    let mut second = frame(Some(vec![128; 10_000]));
    second.header.sequence += 1;
    second.header.timestamp_100ns += 10;
    write_frame(&mut bytes, &first).await.unwrap();
    write_frame(&mut bytes, &second).await.unwrap();
    let mut input = &bytes[..];
    assert_eq!(read_frame(&mut input).await.unwrap(), first);
    assert_eq!(read_frame(&mut input).await.unwrap(), second);
    assert!(input.is_empty());
}

#[tokio::test]
async fn composed_surface_order_and_independent_capture_times_roundtrip() {
    let mut frame = frame(None);
    let ViewMapping::Window { surfaces, .. } = &mut frame.header.mapping else {
        unreachable!()
    };
    let mut popup = surfaces[0].clone();
    popup.window_id = 42;
    popup.geometry.window = [-40, -10, 20, 40];
    popup.geometry.client = [-38, 0, 18, 38];
    popup.capture_timestamp_100ns = 88;
    surfaces[0].enabled = false;
    surfaces[0].foreground = false;
    surfaces.insert(0, popup);
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &frame).await.unwrap();
    assert_eq!(read_frame(&mut &bytes[..]).await.unwrap(), frame);
}

#[test]
fn malformed_surface_routes_cannot_become_a_pointer_mapping() {
    for mutation in 0..6 {
        let mut header = frame(None).header;
        let ViewMapping::Window { surfaces, .. } = &mut header.mapping else {
            unreachable!()
        };
        match mutation {
            0 => surfaces.clear(),
            1 => surfaces.push(surfaces[0].clone()),
            2 => surfaces[0].geometry.capture_origin[0] += 1,
            3 => surfaces[0].window_id = 42,
            4 => surfaces[0].capture_timestamp_100ns = -1,
            _ => surfaces[0].geometry.client = [0; 4],
        }
        assert!(header.validate().is_err());
    }
}

#[tokio::test]
async fn desktop_mapping_roundtrip_has_no_window_identity_or_surfaces() {
    let mut original = frame(None);
    original.header.mapping = ViewMapping::Desktop {
        display_id: 2,
        revision: 9,
        bounds: [-100, -50, 0, 50],
        dpi: 144,
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &original).await.unwrap();
    assert_eq!(read_frame(&mut &bytes[..]).await.unwrap(), original);
    assert!(
        original
            .header
            .mapping
            .matches_target(ViewTarget::Desktop { display_id: 2 })
    );
    assert!(!original.header.mapping.matches_target(ViewTarget::Window {
        app_id: 1,
        window_id: 2
    }));
    for bounds in [
        [-100, -50, 1, 50],
        [i32::MIN, 0, i32::MAX, 100],
        [0, 0, 0, 100],
    ] {
        let mut malformed = original.clone();
        let ViewMapping::Desktop { bounds: target, .. } = &mut malformed.header.mapping else {
            unreachable!()
        };
        *target = bounds;
        assert!(malformed.validate().is_err());
    }
}

#[tokio::test]
async fn hevc_irap_and_delta_frames_roundtrip_and_validate_recovery_nals() {
    // HEVC 2-byte NAL headers: VPS(32)=0x40,0x01; SPS(33)=0x42,0x01;
    // PPS(34)=0x44,0x01; IDR_W_RADL(19)=0x26,0x01; TRAIL_R(1)=0x02,0x01.
    let mut idr = frame(None);
    idr.header.codec = VideoCodec::Hevc;
    idr.h264 = vec![
        0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 0, 1, 0x42, 0x01, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0xc0,
        0, 0, 0, 1, 0x26, 0x01, 0xaf,
    ];
    let mut wire = Vec::new();
    write_frame(&mut wire, &idr).await.unwrap();
    assert_eq!(read_frame(&mut &wire[..]).await.unwrap(), idr);

    let mut delta = idr.clone();
    delta.header.sequence += 1;
    delta.header.keyframe = false;
    delta.h264 = vec![0, 0, 0, 1, 0x02, 0x01, 0xd0];
    let mut wire = Vec::new();
    write_frame(&mut wire, &delta).await.unwrap();
    assert_eq!(read_frame(&mut &wire[..]).await.unwrap(), delta);

    // IRAP without VPS/SPS/PPS is rejected.
    let mut missing_vps = idr.clone();
    missing_vps.h264 = vec![0, 0, 0, 1, 0x26, 0x01, 0xaf];
    assert!(missing_vps.validate().is_err());

    // Mismatched keyframe hint is rejected.
    let mut bad_hint = delta;
    bad_hint.header.keyframe = true;
    assert!(bad_hint.validate().is_err());
}
