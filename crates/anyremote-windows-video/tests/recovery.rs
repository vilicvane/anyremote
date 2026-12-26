//! Public stream-state acceptance using synthetic WARP images and real software MFTs.
//! No window, user capture, network or hardware codec is involved.
#![cfg(windows)]

use anyremote_windows_graphics::{Device, DevicePolicy, Image, PixelFormat};
use anyremote_windows_video::{
    AlphaMode, AlphaPlane, Cancellation, Decoder, DecoderBackend, DecoderOptions, EncodedFrame,
    Encoder, EncoderBackend, EncoderOptions, ErrorKind, FrameTiming, StreamDescription, Wait,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const SIZE: [u32; 2] = [65, 49];
const DURATION: i64 = 166_667;

fn description(generation: u64) -> StreamDescription {
    StreamDescription {
        stream_id: 71,
        generation,
        size: SIZE,
    }
}

fn options() -> EncoderOptions {
    EncoderOptions {
        backend: EncoderBackend::Software,
        bitrate: 1_000_000,
        frame_rate: [60, 1],
        gop_frames: 240,
        max_frame_bytes: 2 * 1024 * 1024,
        max_packet_bytes: 256 * 1024,
        alpha: AlphaMode::Opaque,
        ..Default::default()
    }
}

fn decoder_options() -> DecoderOptions {
    DecoderOptions {
        backend: DecoderBackend::Software,
        max_frame_bytes: 2 * 1024 * 1024,
        max_packet_bytes: 256 * 1024,
        ..Default::default()
    }
}

fn wait(cancellation: &Cancellation) -> Wait<'_> {
    Wait {
        deadline: Instant::now() + Duration::from_secs(10),
        cancellation,
    }
}

fn timing(index: i64) -> FrameTiming {
    FrameTiming {
        timestamp_100ns: index * DURATION,
        duration_100ns: DURATION,
    }
}

fn image(device: &Arc<Device>, size: [u32; 2], pixel: [u8; 4]) -> Image {
    device
        .upload(
            PixelFormat::Bgra8,
            size,
            &pixel.repeat(size[0] as usize * size[1] as usize),
            size[0] * 4,
        )
        .unwrap()
}

struct Fixture {
    device: Arc<Device>,
    image: Image,
    encoder: Encoder,
    decoder: Decoder,
    cancellation: Cancellation,
    next_time: i64,
}

impl Fixture {
    fn new() -> Self {
        let device = Device::new(DevicePolicy::Warp).unwrap();
        let image = image(&device, SIZE, [48, 96, 160, 255]);
        let encoder = Encoder::new(device.clone(), description(1), options()).unwrap();
        let decoder = Decoder::new(device.clone(), decoder_options()).unwrap();
        Self {
            device,
            image,
            encoder,
            decoder,
            cancellation: Cancellation::new().unwrap(),
            next_time: 0,
        }
    }

    fn encode(&mut self) -> EncodedFrame {
        let packet = self
            .encoder
            .encode(
                &self.image,
                timing(self.next_time),
                wait(&self.cancellation),
            )
            .unwrap();
        self.next_time += 1;
        packet
    }

    fn predictive(&mut self) -> EncodedFrame {
        // Some MFTs insert additional IDRs. A static image and long GOP should
        // still produce an actual P frame; never weaken the recovery assertion
        // by accidentally using an independently decodable picture instead.
        for _ in 0..16 {
            let packet = self.encode();
            if !packet.is_keyframe() {
                return packet;
            }
        }
        panic!("software encoder emitted no predictive picture for 16 static frames");
    }

    fn keyframe(&mut self) -> EncodedFrame {
        self.encoder.request_keyframe();
        let packet = self.encode();
        assert!(packet.is_keyframe());
        packet
    }

    fn decode(&mut self, packet: &EncodedFrame) -> anyremote_windows_video::DecodedFrame {
        let frame = self
            .decoder
            .decode(packet, wait(&self.cancellation))
            .unwrap();
        assert_eq!(frame.sequence(), packet.sequence());
        assert_eq!(frame.description(), packet.description());
        assert_eq!(frame.timing(), packet.timing());
        assert_eq!(frame.image().size(), packet.description().size);
        assert!(Arc::ptr_eq(frame.image().device(), &self.device));
        frame
    }
}

#[test]
fn preflight_failures_leave_encoder_sequence_and_decoder_chain_untouched() {
    let mut fixture = Fixture::new();
    let cancelled = Cancellation::new().unwrap();
    cancelled.cancel().unwrap();
    assert_eq!(
        fixture
            .encoder
            .encode(&fixture.image, timing(0), wait(&cancelled))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Cancelled
    );
    assert_eq!(
        fixture
            .encoder
            .encode(&fixture.image, timing(-1), wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidArgument
    );
    let other = Device::new(DevicePolicy::Warp).unwrap();
    let foreign = image(&other, SIZE, [48, 96, 160, 255]);
    assert_eq!(
        fixture
            .encoder
            .encode(&foreign, timing(0), wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        fixture
            .encoder
            .encode(
                &fixture.image,
                timing(0),
                Wait {
                    deadline: Instant::now(),
                    cancellation: &fixture.cancellation
                }
            )
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Deadline
    );

    let first = fixture.encode();
    assert_eq!(first.sequence(), 1);
    assert_eq!(first.timing(), timing(0));
    assert!(first.is_keyframe());
    assert_eq!(
        fixture
            .decoder
            .decode(&first, wait(&cancelled))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::Cancelled
    );
    let retained = fixture.decode(&first);
    let pixels = retained.image().readback().unwrap();
    for channel in 0..3 {
        assert!(pixels[channel].abs_diff([48, 96, 160][channel]) <= 5);
    }
    assert_eq!(pixels[3], 255);

    assert_eq!(
        fixture
            .encoder
            .encode(&fixture.image, timing(0), wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::StaleFrame
    );
    let second = fixture.encode();
    assert_eq!(second.sequence(), 2);
    fixture.decode(&second);
    assert_eq!(
        fixture
            .decoder
            .decode(&first, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::StaleFrame
    );
    let third = fixture.encode();
    fixture.decode(&third);
    drop(fixture);
    assert_eq!(retained.into_image().readback().unwrap(), pixels);
}

#[test]
fn real_predictive_frames_require_idr_after_loss_and_explicit_reset() {
    let mut fixture = Fixture::new();
    let first = fixture.encode();
    fixture.decode(&first);
    let dropped = fixture.predictive();
    let after_loss = fixture.predictive();
    assert!(after_loss.sequence() > dropped.sequence());
    assert!(!after_loss.is_keyframe());
    assert_eq!(
        fixture
            .decoder
            .decode(&after_loss, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::MissingKeyframe
    );
    let recovery = fixture.keyframe();
    fixture.decode(&recovery);

    fixture.decoder.reset();
    let after_reset = fixture.predictive();
    assert_eq!(
        fixture
            .decoder
            .decode(&after_reset, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::MissingKeyframe
    );
    let recovery = fixture.keyframe();
    fixture.decode(&recovery);
    let following = fixture.encode();
    fixture.decode(&following);
}

#[test]
fn generation_replacement_and_native_failure_never_revive_old_packets() {
    let mut fixture = Fixture::new();
    let first = fixture.encode();
    let retained = fixture.decode(&first);
    let original_pixels = retained.image().readback().unwrap();
    let old_unseen_idr = fixture.keyframe();
    let second_description = StreamDescription {
        generation: 2,
        size: [67, 51],
        ..description(1)
    };
    fixture
        .encoder
        .reconfigure(second_description, options())
        .unwrap();
    fixture.image = image(&fixture.device, second_description.size, [160, 48, 96, 255]);
    fixture.next_time = 0;
    let second = fixture.encode();
    assert_eq!(second.sequence(), 1);
    assert_eq!(second.description(), second_description);
    assert!(second.is_keyframe());
    let second_decoded = fixture.decode(&second);
    assert_ne!(
        second_decoded.image().readback().unwrap()[0],
        original_pixels[0]
    );
    assert_eq!(
        fixture
            .decoder
            .decode(&old_unseen_idr, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::StaleFrame
    );

    // This is valid transport metadata and Annex B framing, but the SPS/PPS and
    // slice bodies are deliberately truncated. It must reach the real MFT and
    // fail; observing generation 3 must already have retired generation 2.
    let broken = EncodedFrame::from_parts(
        StreamDescription {
            generation: 3,
            ..second_description
        },
        1,
        timing(0),
        [60, 1],
        vec![0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 0],
        AlphaPlane::Opaque,
    )
    .unwrap();
    let failure = fixture
        .decoder
        .decode(&broken, wait(&fixture.cancellation))
        .err()
        .expect("truncated native H.264 must not decode");
    assert_eq!(failure.kind(), ErrorKind::Platform, "{failure}");
    assert_eq!(
        fixture
            .decoder
            .decode(&second, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::StaleFrame
    );
    fixture
        .encoder
        .reconfigure(
            StreamDescription {
                generation: 3,
                ..second_description
            },
            options(),
        )
        .unwrap();
    fixture.next_time = 0;
    let third = fixture.encode();
    fixture.decode(&third);
    drop(fixture);
    drop(second_decoded);
    assert_eq!(retained.into_image().readback().unwrap(), original_pixels);
}

#[test]
fn packet_limits_reject_before_decode_and_poison_partial_encode_explicitly() {
    let mut fixture = Fixture::new();
    let first = fixture.encode();
    fixture.decode(&first);
    let second = fixture.encode();
    let oversized = EncodedFrame::from_parts(
        StreamDescription {
            generation: 2,
            ..second.description()
        },
        second.sequence(),
        second.timing(),
        second.frame_rate(),
        {
            let mut bytes = second.data().to_vec();
            bytes.resize(decoder_options().max_packet_bytes + 1, 0);
            bytes
        },
        AlphaPlane::Opaque,
    )
    .unwrap();
    assert_eq!(
        fixture
            .decoder
            .decode(&oversized, wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidArgument
    );
    fixture.decode(&second);

    let mut limited = Encoder::new(
        fixture.device.clone(),
        description(8),
        EncoderOptions {
            max_packet_bytes: 32,
            alpha: AlphaMode::Preserve,
            ..options()
        },
    )
    .unwrap();
    let transparent = image(&fixture.device, SIZE, [24, 48, 80, 128]);
    assert_eq!(
        limited
            .encode(&transparent, timing(0), wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidArgument
    );
    assert_eq!(
        limited
            .encode(&fixture.image, timing(1), wait(&fixture.cancellation))
            .err()
            .unwrap()
            .kind(),
        ErrorKind::ResetRequired
    );
    limited.reconfigure(description(9), options()).unwrap();
    let restored = limited
        .encode(&fixture.image, timing(0), wait(&fixture.cancellation))
        .unwrap();
    assert_eq!(restored.sequence(), 1);
    assert!(restored.is_keyframe());
}
