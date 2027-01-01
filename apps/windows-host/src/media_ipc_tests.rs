use super::*;
use anyremote_session::{
    ViewTarget,
    media::{SurfaceMapping, ViewMapping},
};
use std::io::{self, Cursor};

fn geometry() -> Geometry {
    Geometry {
        position_revision: 11,
        layout_revision: 12,
        input_revision: 13,
        window: [-10, -20, -2, -14],
        client: [-9, -19, -3, -15],
        capture_origin: [-10, -20],
    }
}

fn frame(alpha: Option<Vec<u8>>) -> VideoFrame {
    VideoFrame {
        header: VideoHeader {
            attachment: 7,
            mapping_id: 9,
            mapping: ViewMapping::Window {
                window_id: 8,
                geometry: geometry(),
                surfaces: vec![SurfaceMapping {
                    window_id: 8,
                    geometry: geometry(),
                    enabled: true,
                    foreground: true,
                    capture_timestamp_100ns: 100,
                }],
            },
            stream_id: 7,
            generation: 2,
            sequence: 3,
            size: [8, 6],
            frame_rate: [60, 1],
            timestamp_100ns: 120,
            capture_timestamp_100ns: 100,
            duration_100ns: 166_667,
            keyframe: true,
            codec: anyremote_session::media::VideoCodec::H264,
        },
        h264: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
        alpha,
    }
}

struct Fragmented<R>(R);
impl<R: Read> Read for Fragmented<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = output.len().min(3);
        self.0.read(&mut output[..count])
    }
}

/// A bad declared size must fail before even trying to read payload bytes.
struct HeaderOnly(Cursor<Vec<u8>>);
impl Read for HeaderOnly {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        assert!(
            self.0.position() < self.0.get_ref().len() as u64,
            "invalid header reached payload read"
        );
        self.0.read(output)
    }
}

fn header_only(header: &impl Serialize) -> HeaderOnly {
    let mut bytes = Vec::new();
    write_json(&mut bytes, header).unwrap();
    HeaderOnly(Cursor::new(bytes))
}

#[test]
fn binary_frames_preserve_metadata_alpha_and_the_following_event() {
    for alpha in [None, Some((0..48).map(|i| (i * 37) as u8).collect())] {
        let expected = frame(alpha);
        let mut wire = Vec::new();
        write_event(
            &mut wire,
            &Event::Frame {
                revision: 41,
                frame: Box::new(expected.clone()),
            },
        )
        .unwrap();
        write_event(&mut wire, &Event::Applied { operation: 42 }).unwrap();
        let mut reader = Fragmented(Cursor::new(&wire));
        match read_event(&mut reader).unwrap() {
            Event::Frame { revision, frame } => {
                assert_eq!(revision, 41);
                assert_eq!(*frame, expected);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(
            read_event(&mut reader).unwrap(),
            Event::Applied { operation: 42 }
        ));
        assert_eq!(reader.0.position(), wire.len() as u64);
    }
}

#[test]
fn every_truncated_frame_boundary_is_rejected() {
    let mut wire = Vec::new();
    write_event(
        &mut wire,
        &Event::Frame {
            revision: 19,
            frame: Box::new(frame(Some(vec![127; 48]))),
        },
    )
    .unwrap();
    for length in 0..wire.len() {
        assert!(
            read_event(&mut &wire[..length]).is_err(),
            "accepted truncated frame at {length}/{} bytes",
            wire.len()
        );
    }
}

#[test]
fn metadata_prefix_limits_reject_before_body_read() {
    for length in [0, MAX_METADATA as u32 + 1, u32::MAX] {
        let bytes = length.to_le_bytes().to_vec();
        assert!(read_command(&mut HeaderOnly(Cursor::new(bytes.clone()))).is_err());
        assert!(read_event(&mut HeaderOnly(Cursor::new(bytes))).is_err());
    }
}

#[test]
fn metadata_limit_is_exact_and_oversized_writes_are_atomic() {
    let overhead = serde_json::to_vec(&EventHeader::Failed {
        message: String::new(),
    })
    .unwrap()
    .len();
    let message = "x".repeat(MAX_METADATA - overhead);
    let mut bytes = Vec::new();
    write_event(
        &mut bytes,
        &Event::Failed {
            message: message.clone(),
        },
    )
    .unwrap();
    assert_eq!(bytes.len(), MAX_METADATA + 4);
    assert!(
        matches!(read_event(&mut &bytes[..]).unwrap(), Event::Failed { message: decoded } if decoded == message)
    );

    let mut destination = vec![0xab];
    assert!(
        write_event(
            &mut destination,
            &Event::Failed {
                message: format!("{message}x"),
            },
        )
        .is_err()
    );
    assert_eq!(destination, [0xab]);
}

#[test]
fn frame_lengths_and_alpha_layout_reject_before_payload_allocation() {
    let header = frame(None).header;
    for (h264, alpha) in [
        (0, 0),
        (u32::MAX, 0),
        (MAX_FRAME_BYTES as u32 + 1, 0),
        (MAX_FRAME_BYTES as u32, 48),
        (16, u32::MAX),
        (16, 47),
        (16, 49),
    ] {
        let mut reader = header_only(&EventHeader::Frame {
            revision: 1,
            header: header.clone(),
            h264,
            alpha,
        });
        assert!(
            read_event(&mut reader).is_err(),
            "accepted lengths {h264}/{alpha}"
        );
    }
    let mut header = header;
    header.size = [u32::MAX, u32::MAX];
    assert!(
        read_event(&mut header_only(&EventHeader::Frame {
            revision: 1,
            header,
            h264: 16,
            alpha: 0,
        }))
        .is_err()
    );
}

#[test]
fn malformed_picture_is_rejected_on_both_sides() {
    let mut invalid = frame(None);
    invalid.header.keyframe = false;
    let mut wire = Vec::new();
    assert!(
        write_event(
            &mut wire,
            &Event::Frame {
                revision: 1,
                frame: Box::new(invalid.clone()),
            },
        )
        .is_err()
    );
    assert!(wire.is_empty());

    // Bypass the encoder-side check to model a faulty child process.
    write_json(
        &mut wire,
        &EventHeader::Frame {
            revision: 1,
            header: invalid.header,
            h264: invalid.h264.len() as u32,
            alpha: 0,
        },
    )
    .unwrap();
    wire.extend(invalid.h264);
    assert!(read_event(&mut &wire[..]).is_err());
}

#[test]
fn commands_preserve_scene_identity_and_are_individually_framed() {
    let scene = SceneSpec {
        identity: Attachment {
            id: 1,
            connection_id: 2,
            target: ViewTarget::Window {
                app_id: 3,
                window_id: 4,
            },
        },
        revision: 5,
        capture_epoch: 2,
        source: SceneSource::WindowFamily {
            allow_translation: false,
            preserve_alpha: false,
            video_tier: super::VideoTier::Active,
            drag_visual: Some(super::DragVisualSpec {
                detached: None,
                press: 15,
                hwnd: 0x7890,
                pid: 12,
                thread_id: 13,
            }),
            surfaces: vec![SurfaceSpec {
                window_id: 4,
                hwnd: 0x1234,
                pid: 6,
                thread_id: 7,
                geometry: geometry(),
                dpi: 144,
                visible: true,
                enabled: false,
                minimized: false,
                foreground: false,
            }],
        },
    };
    let commands = [
        Command::Configure {
            operation: 9,
            scene: Some(scene),
        },
        Command::Configure {
            operation: 10,
            scene: None,
        },
        Command::Credit {
            attachment: 1,
            delivered: false,
        },
        Command::RefreshFrame { attachment: 1 },
        Command::Keyframe { attachment: 1 },
        Command::SetBitrateScale { scale_pct: 65 },
        Command::SetVideoCodec {
            codec: anyremote_session::media::VideoCodec::Hevc,
        },
        Command::Shutdown { operation: 11 },
    ];
    let mut wire = Vec::new();
    for command in &commands {
        write_command(&mut wire, command).unwrap();
    }
    let mut reader = Fragmented(Cursor::new(&wire));
    for expected in &commands {
        let actual = read_command(&mut reader).unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    assert_eq!(reader.0.position(), wire.len() as u64);
    let mut one = Vec::new();
    write_command(&mut one, &commands[0]).unwrap();
    for end in 0..one.len() {
        assert!(
            read_command(&mut &one[..end]).is_err(),
            "truncated command at {end}"
        );
    }
}

fn monitor() -> MonitorSpec {
    MonitorSpec {
        display_id: 19,
        revision: 23,
        device_name: "\\\\.\\DISPLAY2".into(),
        bounds: [-8, -6, 0, 0],
        virtual_bounds: [-8, -6, 1920, 1080],
        dpi: [144, 144],
        primary: false,
    }
}

#[test]
fn monitor_scene_and_pixels_keep_display_identity_without_window_fields() {
    let scene = SceneSpec {
        identity: Attachment {
            id: 7,
            connection_id: 2,
            target: ViewTarget::Desktop { display_id: 19 },
        },
        revision: 5,
        capture_epoch: 0,
        source: SceneSource::Monitor {
            spec: monitor(),
            paused: false,
        },
    };
    let mut command = Vec::new();
    write_command(
        &mut command,
        &Command::Configure {
            operation: 9,
            scene: Some(scene.clone()),
        },
    )
    .unwrap();
    assert!(
        matches!(read_command(&mut &command[..]).unwrap(), Command::Configure { operation: 9, scene: Some(decoded) } if decoded == scene)
    );

    let mut expected = frame(None);
    expected.header.mapping = monitor().mapping().unwrap();
    let mut wire = Vec::new();
    write_event(
        &mut wire,
        &Event::Frame {
            revision: 5,
            frame: Box::new(expected.clone()),
        },
    )
    .unwrap();
    let Event::Frame { frame: actual, .. } =
        read_event(&mut Fragmented(Cursor::new(wire))).unwrap()
    else {
        panic!("expected monitor pixels")
    };
    assert_eq!(*actual, expected);
    assert!(!actual.header.mapping.matches_target(ViewTarget::Window {
        app_id: 1,
        window_id: 19
    }));
    assert!(actual.header.mapping.window().is_none());
}

#[test]
fn monitor_size_mismatch_is_rejected_before_payload_read() {
    let mut header = frame(None).header;
    header.mapping = monitor().mapping().unwrap();
    header.size[0] += 1;
    assert!(
        read_event(&mut header_only(&EventHeader::Frame {
            revision: 1,
            header,
            h264: 16,
            alpha: 0
        }))
        .is_err()
    );
    let mut spec = monitor();
    spec.dpi[1] = 192;
    assert!(spec.mapping().is_err());
}

#[test]
fn monitor_scene_paused_flag_roundtrips_and_defaults_to_false() {
    let paused_scene = SceneSpec {
        identity: Attachment {
            id: 7,
            connection_id: 2,
            target: ViewTarget::Desktop { display_id: 19 },
        },
        revision: 5,
        capture_epoch: 0,
        source: SceneSource::Monitor {
            spec: monitor(),
            paused: true,
        },
    };
    let mut wire = Vec::new();
    write_command(
        &mut wire,
        &Command::Configure {
            operation: 12,
            scene: Some(paused_scene.clone()),
        },
    )
    .unwrap();
    assert!(matches!(
        read_command(&mut &wire[..]).unwrap(),
        Command::Configure {
            operation: 12,
            scene: Some(decoded),
        } if decoded == paused_scene
    ));

    // Legacy JSON without an explicit `paused` field defaults to `false`.
    let mut value = serde_json::to_value(&paused_scene).unwrap();
    assert!(
        value["source"]["Monitor"]
            .as_object_mut()
            .unwrap()
            .remove("paused")
            .is_some()
    );
    let decoded: SceneSpec = serde_json::from_value(value).unwrap();
    assert!(matches!(
        decoded.source,
        SceneSource::Monitor { paused: false, .. }
    ));
}
