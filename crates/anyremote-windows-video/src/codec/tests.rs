use super::*;
use std::time::{Duration, Instant};

#[path = "contention_tests.rs"]
mod contention;

fn config() -> Config {
    Config {
        codec: crate::VideoCodec::H264,
        coded_size: [64, 64],
        frame_rate: [60, 1],
        bitrate: 500_000,
        peak_bitrate: None,
        qp: None,
        gop: 3,
        max_sample_bytes: 1024 * 1024,
        max_packet_bytes: 1024 * 1024,
    }
}
fn decoder(size: [u32; 2]) -> Decoder {
    Decoder::new(
        crate::VideoCodec::H264,
        size,
        [60, 1],
        DecodeSelection::Software,
        None,
        1024 * 1024,
        1024 * 1024,
    )
    .unwrap()
}
fn wait(cancellation: &Cancellation) -> Wait<'_> {
    Wait {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation,
    }
}

#[test]
fn compressed_input_reserves_the_native_minimum_and_keeps_the_payload_length() {
    let decoder = decoder([64, 64]);
    let transform = &decoder.core.transform;
    let id = decoder.core.input;
    let data = [0, 0, 0, 1, 9, 16];
    let mut info = MFT_INPUT_STREAM_INFO::default();
    // SAFETY: The live decoder owns the negotiated input stream.
    unsafe { transform.GetInputStreamInfo(id, &mut info).unwrap() };
    let capacity = (info.cbSize as usize).max(data.len());
    let input = input_sample(transform, id, &data, 0, 166_667, capacity, false).unwrap();
    // SAFETY: The sample retains its one input buffer during the size queries.
    unsafe {
        let buffer = input.GetBufferByIndex(0).unwrap();
        assert!(buffer.GetMaxLength().unwrap() as usize >= capacity);
        assert_eq!(buffer.GetCurrentLength().unwrap() as usize, data.len());
    }
    assert_eq!(bytes(&input, data.len()).unwrap(), data);
    assert_eq!(
        input_sample(transform, id, &data, 0, 166_667, capacity - 1, false)
            .unwrap_err()
            .downcast_ref::<Failure>(),
        Some(&Failure::Protocol("input sample exceeds allocation limit")),
    );
}

// This failure diagnostic is exclusive to the generated 64x64 test below,
// never production/native capture. Oversized packets are explicitly omitted.
fn synthetic_replay(packet: &[u8]) -> String {
    if packet.len() > 4096 {
        return format!(
            "synthetic_packet_hex=omitted bytes={} limit=4096",
            packet.len()
        );
    }
    let hex: String = packet.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("synthetic_packet_hex={hex}")
}

#[test]
fn software_frames_preserve_order_and_every_idr_restarts_a_decoder() {
    let config = config();
    let cancellation = Cancellation::new().unwrap();
    let mut encoder = Encoder::new(config.clone(), Selection::Software, None).unwrap();
    let mut decoder = decoder(config.coded_size);
    let mut natural_idrs = 0;
    for index in 0..8 {
        let value = if index % 2 == 0 { 16 } else { 235 };
        let mut input = vec![value; 64 * 64];
        input.resize(64 * 64 * 3 / 2, 128);
        let time = index * 166_667;
        let wait = wait(&cancellation);
        let (packet, _) = encoder
            .encode_nv12(&input, time, 166_667, index == 4, &wait)
            .unwrap();
        let context = format!(
            "frame={index} force_idr={} time={time} duration=166667 bytes={} nals={:?}",
            index == 0 || index == 4,
            packet.len(),
            nal_types(&packet),
        );
        let output = decoder
            .decode_nv12(&packet, time, 166_667, &wait)
            .unwrap_or_else(|error| {
                panic!(
                    "continued decoder: {context}: {error:#}; {}",
                    synthetic_replay(&packet)
                )
            });
        assert_eq!(output.len(), input.len());
        assert!(
            output[..64 * 64]
                .iter()
                .all(|&pixel| (i16::from(pixel) - i16::from(value)).abs() <= 4)
        );
        let nals = nal_types(&packet);
        if index == 0 || index == 4 {
            assert!(nals.contains(&5));
        }
        if nals.contains(&5) {
            assert!(nals.contains(&7) && nals.contains(&8));
            if index != 0 && index != 4 {
                natural_idrs += 1;
            }
            let mut fresh = self::decoder(config.coded_size);
            assert_eq!(
                fresh
                    .decode_nv12(&packet, time, 166_667, &wait)
                    .unwrap_or_else(|error| {
                        panic!(
                            "fresh decoder: {context}: {error:#}; {}",
                            synthetic_replay(&packet)
                        )
                    }),
                output,
                "fresh decoder pixels: {context}"
            );
        }
    }
    assert!(
        natural_idrs > 0,
        "configured GOP must exercise unrequested IDR recovery"
    );
}

#[test]
fn malformed_samples_and_mismatched_sps_poison_reference_chains() {
    let cancellation = Cancellation::new().unwrap();
    let mut encoder = Encoder::new(config(), Selection::Software, None).unwrap();
    let input = vec![128; 64 * 64 * 3 / 2];
    let (first, _) = encoder
        .encode_nv12(&input, 0, 166_667, false, &wait(&cancellation))
        .unwrap();
    assert!(
        encoder
            .encode_nv12(&[0], 166_667, 166_667, false, &wait(&cancellation))
            .is_err()
    );
    assert_eq!(
        encoder
            .encode_nv12(&input, 166_667, 166_667, false, &wait(&cancellation))
            .unwrap_err()
            .downcast_ref::<Failure>(),
        Some(&Failure::Poisoned)
    );

    let mut malformed = decoder([64, 64]);
    assert!(
        malformed
            .decode_nv12(&[0], 0, 166_667, &wait(&cancellation))
            .is_err()
    );
    assert_eq!(
        malformed
            .decode_nv12(&first, 166_667, 166_667, &wait(&cancellation))
            .unwrap_err()
            .downcast_ref::<Failure>(),
        Some(&Failure::Poisoned)
    );

    let mut wrong_dimensions = decoder([128, 64]);
    let error = wrong_dimensions
        .decode_nv12(&first, 0, 166_667, &wait(&cancellation))
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<Failure>(), Some(Failure::Protocol(_))),
        "{error:#}"
    );
    assert_eq!(
        wrong_dimensions
            .decode_nv12(&first, 166_667, 166_667, &wait(&cancellation))
            .unwrap_err()
            .downcast_ref::<Failure>(),
        Some(&Failure::Poisoned)
    );
}

#[test]
fn missing_output_is_a_protocol_failure_without_hiding_the_native_cause() {
    let error = decoder_output_error(
        windows::core::Error::from_hresult(MF_E_TRANSFORM_NEED_MORE_INPUT).into(),
    );
    assert_eq!(
        error.downcast_ref::<Failure>(),
        Some(&Failure::Protocol(
            "decoder needs more input after a complete access unit"
        ))
    );
    assert_eq!(
        error.downcast_ref::<windows::core::Error>().unwrap().code(),
        MF_E_TRANSFORM_NEED_MORE_INPUT
    );
    let public = crate::Error::from(error);
    assert_eq!(public.kind(), crate::ErrorKind::Platform);
    assert_eq!(public.hresult(), Some(MF_E_TRANSFORM_NEED_MORE_INPUT.0));

    let unrelated = decoder_output_error(
        windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL).into(),
    );
    assert!(unrelated.downcast_ref::<Failure>().is_none());
    assert_eq!(
        crate::Error::from(unrelated).hresult(),
        Some(windows::Win32::Foundation::E_FAIL.0)
    );
}

#[test]
fn pending_input_release_preserves_cancellation_deadline_and_original_hresult() {
    let _runtime = Runtime::new().unwrap();
    for cancelled in [false, true] {
        // SAFETY: This thread owns the MF runtime and both sample references.
        let sample: IMFSample = unsafe { MFCreateTrackedSample().unwrap() }.cast().unwrap();
        let retained = sample.clone();
        let cancellation = Cancellation::new().unwrap();
        let worker_cancel = cancellation.clone();
        let worker = std::thread::spawn(move || {
            if cancelled {
                worker_cancel.cancel().unwrap();
            }
        });
        let deadline = Instant::now()
            + if cancelled {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(2)
            };
        let error = wait_input_release(
            sample,
            &Wait {
                deadline,
                cancellation: &cancellation,
            },
            D3D11_INPUT_RELEASE_GRACE,
            windows::core::Error::from_hresult(MF_E_TRANSFORM_NEED_MORE_INPUT).into(),
        )
        .unwrap_err();
        worker.join().unwrap();
        assert_eq!(
            error.downcast_ref::<Failure>(),
            Some(&if cancelled {
                Failure::Cancelled
            } else {
                Failure::Deadline
            })
        );
        let public = crate::Error::from(error);
        assert_eq!(
            public.kind(),
            if cancelled {
                crate::ErrorKind::Cancelled
            } else {
                crate::ErrorKind::Deadline
            }
        );
        assert_eq!(public.hresult(), Some(MF_E_TRANSFORM_NEED_MORE_INPUT.0));
        // A callback after the wait has retired retains only its event. Release
        // it while MF is still initialized; it never accesses a dropped codec.
        drop(retained);
    }
}

#[test]
fn d3d11_decoders_on_same_device_share_one_dxgi_manager_and_release_on_drop() {
    use anyremote_windows_graphics::DevicePolicy;

    let _runtime = Runtime::new().unwrap();
    let dev1 = Device::new(DevicePolicy::Warp).unwrap();
    let dev2 = Device::new(DevicePolicy::Warp).unwrap();

    let m1a = SharedDxgiManager::acquire(dev1.clone()).unwrap();
    let m1b = SharedDxgiManager::acquire(dev1.clone()).unwrap();
    let m2 = SharedDxgiManager::acquire(dev2.clone()).unwrap();

    assert!(Arc::ptr_eq(&m1a, &m1b));
    assert_eq!(m1a.manager.as_raw(), m1b.manager.as_raw());
    assert!(!Arc::ptr_eq(&m1a, &m2));
    assert_ne!(m1a.manager.as_raw(), m2.manager.as_raw());

    let key1 = dev1.raw().as_raw() as usize;
    let key2 = dev2.raw().as_raw() as usize;
    drop((m1a, m1b));
    {
        let guard = DXGI_MANAGERS.lock().unwrap();
        let map = guard.as_ref().unwrap();
        assert!(!map.contains_key(&key1));
        assert!(map.contains_key(&key2));
    }
    drop(m2);
    {
        let guard = DXGI_MANAGERS.lock().unwrap();
        let map = guard.as_ref().unwrap();
        assert!(!map.contains_key(&key2));
    }

    if let Ok(hw) = Device::new(DevicePolicy::Hardware) {
        let d1 = Decoder::new(
            crate::VideoCodec::H264,
            [64, 64],
            [30, 1],
            DecodeSelection::D3d11,
            Some(hw.clone()),
            1024 * 1024,
            1024 * 1024,
        );
        let d2 = Decoder::new(
            crate::VideoCodec::H264,
            [128, 64],
            [30, 1],
            DecodeSelection::D3d11,
            Some(hw.clone()),
            1024 * 1024,
            1024 * 1024,
        );
        if let (Ok(d1), Ok(d2)) = (d1, d2) {
            let mgr1 = d1.core.manager.as_ref().unwrap();
            let mgr2 = d2.core.manager.as_ref().unwrap();
            assert!(Arc::ptr_eq(mgr1, mgr2));
        }
    }
}

#[test]
fn peak_constrained_vbr_roundtrips_and_rejects_invalid_peak() {
    let invalid = Config {
        peak_bitrate: Some(400_000),
        ..config()
    };
    assert!(Encoder::new(invalid, Selection::Software, None).is_err());

    let vbr = Config {
        codec: crate::VideoCodec::H264,
        coded_size: [128, 128],
        frame_rate: [60, 1],
        bitrate: 4_000_000,
        peak_bitrate: Some(8_000_000),
        qp: None,
        gop: 60,
        max_sample_bytes: 2 * 1024 * 1024,
        max_packet_bytes: 1024 * 1024,
    };
    let cancellation = Cancellation::new().unwrap();
    let mut encoder = Encoder::new(vbr.clone(), Selection::Software, None).unwrap();
    let mut dec = decoder(vbr.coded_size);
    let mut input = vec![180u8; 128 * 128];
    input.resize(128 * 128 * 3 / 2, 128);
    let (packet, _) = encoder
        .encode_nv12(&input, 0, 166_667, false, &wait(&cancellation))
        .unwrap();
    let decoded = dec
        .decode_nv12(&packet, 0, 166_667, &wait(&cancellation))
        .unwrap();
    assert_eq!(decoded.len(), input.len());

    if let Ok(hw) = Device::new(anyremote_windows_graphics::DevicePolicy::Hardware) {
        let mut hw_enc = crate::Encoder::new(
            hw.clone(),
            crate::StreamDescription {
                stream_id: 99,
                generation: 1,
                size: [1920, 1080],
            },
            crate::EncoderOptions {
                backend: crate::EncoderBackend::Hardware,
                bitrate: 16_000_000,
                peak_bitrate: Some(28_000_000),
                frame_rate: [60, 1],
                gop_frames: 65_535,
                alpha: crate::AlphaMode::Opaque,
                ..Default::default()
            },
        );
        if let Ok(ref mut enc) = hw_enc {
            let pixels = vec![96u8; 1920 * 1080 * 4];
            let image = hw
                .upload(PixelFormat::Bgra8, [1920, 1080], &pixels, 1920 * 4)
                .unwrap();
            let frame = enc
                .encode(
                    &image,
                    crate::FrameTiming {
                        timestamp_100ns: 0,
                        duration_100ns: 166_667,
                    },
                    crate::Wait {
                        deadline: Instant::now() + Duration::from_secs(5),
                        cancellation: &cancellation,
                    },
                )
                .unwrap();
            assert!(frame.is_keyframe());
            // Dynamically lower bitrate for a background view and encode a delta frame
            // on the same generation without poisoning or forcing an IDR.
            enc.set_bitrate(4_000_000, Some(8_000_000)).unwrap();
            let delta = enc
                .encode(
                    &image,
                    crate::FrameTiming {
                        timestamp_100ns: 166_667,
                        duration_100ns: 166_667,
                    },
                    crate::Wait {
                        deadline: Instant::now() + Duration::from_secs(5),
                        cancellation: &cancellation,
                    },
                )
                .unwrap();
            assert_eq!(delta.description().generation, 1);
            assert_eq!(delta.sequence(), 2);
            // Invalid peak < mean is rejected without poisoning the live encoder.
            assert!(enc.set_bitrate(12_000_000, Some(8_000_000)).is_err());
            enc.set_bitrate(16_000_000, Some(28_000_000)).unwrap();
        }
    }
}

#[test]
fn vbv_buffer_bytes_bounds_burst_with_crisp_text_floor() {
    assert_eq!(vbv_buffer_bytes(28_000_000, Some(42_000_000)), 700_000);
    assert_eq!(vbv_buffer_bytes(12_000_000, Some(18_000_000)), 300_000);
    assert_eq!(vbv_buffer_bytes(300_000, Some(600_000)), 256 * 1024);
    assert_eq!(vbv_buffer_bytes(24_000_000, None), 400_000);
}

#[test]
fn encoder_rate_control_policy_keeps_low_latency_preset_and_caches_max_qp() {
    use crate::VideoCodec::{H264, Hevc};
    assert_eq!(quality_vs_speed_for_codec(H264), 33);
    assert_eq!(quality_vs_speed_for_codec(Hevc), 66);
    assert_eq!(max_qp_for_bitrate(H264, [2880, 1824], 28_000_000), 36);
    assert_eq!(max_qp_for_bitrate(H264, [2880, 1824], 14_000_000), 44);
    assert_eq!(max_qp_for_bitrate(H264, [2880, 1824], 9_000_000), 51);
    assert_eq!(max_qp_for_bitrate(Hevc, [2880, 1824], 28_000_000), 34);
    assert_eq!(max_qp_for_bitrate(Hevc, [2880, 1824], 14_000_000), 42);
    assert_eq!(max_qp_for_bitrate(Hevc, [2880, 1824], 6_000_000), 46);
    assert_eq!(max_qp_for_bitrate(Hevc, [2880, 1824], 3_000_000), 50);

    let mut encoder = Encoder::new(config(), Selection::Software, None).unwrap();
    assert_eq!(encoder.active_max_qp, Some(36));
    encoder.set_max_qp(None).unwrap();
    assert_eq!(encoder.active_max_qp, Some(36));
    encoder.set_max_qp(Some(20)).unwrap();
    assert_eq!(encoder.active_max_qp, Some(20));
    encoder.set_max_qp(Some(5)).unwrap();
    assert_eq!(encoder.active_max_qp, Some(12));
    encoder.set_max_qp(Some(99)).unwrap();
    assert_eq!(encoder.active_max_qp, Some(51));
    encoder.set_max_qp(Some(20)).unwrap();
    assert_eq!(encoder.active_max_qp, Some(20));
    encoder.set_bitrate(1_000_000, Some(1_500_000)).unwrap();
    assert_eq!(encoder.active_max_qp, Some(36));
}

#[test]
fn hardware_hevc_encode_and_d3d11_decode_roundtrip_low_latency() {
    let Ok(hw) = Device::new(anyremote_windows_graphics::DevicePolicy::Hardware) else {
        return;
    };
    let enc_ok = crate::probe_hardware_encoder(hw.clone(), crate::VideoCodec::Hevc);
    let dec_ok = crate::probe_d3d11_decoder(hw.clone(), crate::VideoCodec::Hevc);
    eprintln!("HEVC probe on host GPU: hw_encoder={enc_ok} d3d11_decoder={dec_ok}");
    if !enc_ok || !dec_ok {
        return;
    }

    let cancellation = Cancellation::new().unwrap();
    let desc = crate::StreamDescription {
        stream_id: 77,
        generation: 1,
        size: [1920, 1080],
    };
    let mut enc = crate::Encoder::new(
        hw.clone(),
        desc,
        crate::EncoderOptions {
            backend: crate::EncoderBackend::Hardware,
            codec: crate::VideoCodec::Hevc,
            bitrate: 8_000_000,
            peak_bitrate: Some(12_000_000),
            frame_rate: [60, 1],
            gop_frames: 65_535,
            alpha: crate::AlphaMode::Opaque,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!("HEVC encoder backend: {}", enc.backend_name());

    let mut dec = crate::Decoder::new(
        hw.clone(),
        crate::DecoderOptions {
            backend: crate::DecoderBackend::D3d11,
            codec: crate::VideoCodec::Hevc,
            ..Default::default()
        },
    )
    .unwrap();

    for index in 0..5i64 {
        let color: [u8; 4] = if index % 2 == 0 {
            [40, 160, 220, 255]
        } else {
            [210, 80, 60, 255]
        };
        let mut pixels = Vec::with_capacity(1920 * 1080 * 4);
        for _ in 0..(1920 * 1080) {
            pixels.extend_from_slice(&color);
        }
        let image = hw
            .upload(PixelFormat::Bgra8, [1920, 1080], &pixels, 1920 * 4)
            .unwrap();
        let wait = crate::Wait {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancellation,
        };
        let packet = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: index * 166_667,
                    duration_100ns: 166_667,
                },
                wait,
            )
            .unwrap();
        assert_eq!(packet.codec(), crate::VideoCodec::Hevc);
        assert_eq!(packet.is_keyframe(), index == 0);
        if index == 2 {
            // Exercise decode_discard on an intermediate HEVC P-frame.
            dec.decode_discard(&packet, wait).unwrap();
            enc.set_bitrate(4_000_000, Some(6_000_000)).unwrap();
        } else {
            let decoded = dec.decode_native(&packet, wait).unwrap();
            assert_eq!(decoded.image().format(), PixelFormat::Nv12);
            assert_eq!(decoded.sequence(), (index + 1) as u64);
            // Verify BT.709 color accuracy on the first IDR and final P-frame.
            if index == 0 || index == 4 {
                let converter =
                    anyremote_windows_graphics::ColorConverter::new(hw.clone()).unwrap();
                let bgra = converter.to_bgra(decoded.image()).unwrap();
                let sample = bgra.crop([960, 540], [4, 4]).unwrap().readback().unwrap();
                for ch in 0..3 {
                    let diff = (i16::from(sample[ch]) - i16::from(color[ch])).abs();
                    assert!(
                        diff <= 8,
                        "HEVC frame={index} channel={ch} got={} expected={}",
                        sample[ch],
                        color[ch]
                    );
                }
            }
        }
        eprintln!(
            "HEVC frame={index} key={} bytes={} dec_backend={:?}",
            packet.is_keyframe(),
            packet.data().len(),
            dec.backend_name(),
        );
    }

    // Mid-stream forced IDR on the same generation (same live decoder).
    enc.request_keyframe();
    {
        let mut pixels = Vec::with_capacity(1920 * 1080 * 4);
        for _ in 0..(1920 * 1080) {
            pixels.extend_from_slice(&[30, 200, 90, 255]);
        }
        let image = hw
            .upload(PixelFormat::Bgra8, [1920, 1080], &pixels, 1920 * 4)
            .unwrap();
        let wait = crate::Wait {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancellation,
        };
        let idr = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: 5 * 166_667,
                    duration_100ns: 166_667,
                },
                wait,
            )
            .unwrap();
        assert!(idr.is_keyframe());
        let decoded = dec.decode_native(&idr, wait).unwrap();
        assert_eq!(decoded.sequence(), 6);
        let delta = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: 6 * 166_667,
                    duration_100ns: 166_667,
                },
                wait,
            )
            .unwrap();
        assert!(!delta.is_keyframe());
        let decoded = dec.decode_native(&delta, wait).unwrap();
        assert_eq!(decoded.sequence(), 7);
    }

    // Reconfigure HEVC across non-64/non-32-aligned popup/resize dimensions
    // on the same Decoder instance (matching real attachment popup transitions).
    for (gen_idx, dim) in [
        (2u64, [2880u32, 1824u32]),
        (3, [2890, 1830]),
        (4, [301, 199]),
    ] {
        enc.reconfigure(
            crate::StreamDescription {
                stream_id: 77,
                generation: gen_idx,
                size: dim,
            },
            crate::EncoderOptions {
                backend: crate::EncoderBackend::Hardware,
                codec: crate::VideoCodec::Hevc,
                bitrate: 12_000_000,
                peak_bitrate: Some(18_000_000),
                frame_rate: [60, 1],
                gop_frames: 65_535,
                alpha: crate::AlphaMode::Opaque,
                ..Default::default()
            },
        )
        .unwrap();
        let pixels = vec![120u8; dim[0] as usize * dim[1] as usize * 4];
        let image = hw
            .upload(PixelFormat::Bgra8, dim, &pixels, dim[0] * 4)
            .unwrap();
        let wait = crate::Wait {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancellation,
        };
        let p0 = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: 0,
                    duration_100ns: 166_667,
                },
                wait,
            )
            .unwrap();
        assert!(p0.is_keyframe());
        let d0 = dec.decode_native(&p0, wait).unwrap();
        assert_eq!(d0.description().size, dim);
        let p1 = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: 166_667,
                    duration_100ns: 166_667,
                },
                wait,
            )
            .unwrap();
        assert!(!p1.is_keyframe());
        let d1 = dec.decode_native(&p1, wait).unwrap();
        assert_eq!(d1.sequence(), 2);
        eprintln!(
            "HEVC reconfigure gen={gen_idx} size={dim:?} coded={:?} idr_bytes={} delta_bytes={}",
            p0.description().coded_size().unwrap(),
            p0.data().len(),
            p1.data().len()
        );
    }

    // Also probe minimum coded dimensions on hardware HEVC (e.g. small popup 128x64 vs 160x160).
    for dim in [[64, 64], [128, 64], [160, 160], [301, 199]] {
        let small = crate::Encoder::new(
            hw.clone(),
            crate::StreamDescription {
                stream_id: 78,
                generation: 1,
                size: dim,
            },
            crate::EncoderOptions {
                backend: crate::EncoderBackend::Hardware,
                codec: crate::VideoCodec::Hevc,
                bitrate: 2_000_000,
                peak_bitrate: Some(4_000_000),
                frame_rate: [60, 1],
                gop_frames: 65_535,
                alpha: crate::AlphaMode::Opaque,
                ..Default::default()
            },
        );
        eprintln!("HEVC encoder init for {dim:?}: ok={}", small.is_ok());
    }
}

#[test]
fn unreleased_tracked_input_after_need_more_input_fails_fast_as_platform_error() {
    let _runtime = Runtime::new().unwrap();
    // Simulate a synchronous MFT that parked the compressed sample waiting for
    // more input (never releasing its refcount) while the caller passed a 2 s
    // outer frame deadline.
    // SAFETY: This thread owns the MF runtime and both sample references.
    let sample: IMFSample = unsafe { MFCreateTrackedSample().unwrap() }.cast().unwrap();
    let parked = sample.clone();
    let cancellation = Cancellation::new().unwrap();
    let start = Instant::now();
    let outer = Wait {
        deadline: start + Duration::from_secs(2),
        cancellation: &cancellation,
    };
    let original = wait_input_release(
        sample,
        &outer,
        D3D11_INPUT_RELEASE_GRACE,
        windows::core::Error::from_hresult(MF_E_TRANSFORM_NEED_MORE_INPUT).into(),
    )
    .unwrap()
    .expect("grace expiry with live outer wait must return original NEED_MORE_INPUT error");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "parked input release wait must fail fast instead of blocking for 2 s (took {elapsed:?})"
    );
    let public = crate::Error::from(decoder_output_error(original));
    assert_eq!(public.kind(), crate::ErrorKind::Platform);
    assert_eq!(public.hresult(), Some(MF_E_TRANSFORM_NEED_MORE_INPUT.0));
    drop(parked);
}

#[test]
fn hardware_h264_tier_promotion_and_mid_stream_idr_roundtrip_on_d3d11_decoder() {
    let Ok(hw) = Device::new(anyremote_windows_graphics::DevicePolicy::Hardware) else {
        return;
    };
    let cancellation = Cancellation::new().unwrap();
    let desc = crate::StreamDescription {
        stream_id: 88,
        generation: 1,
        size: [1920, 1080],
    };
    let Ok(mut enc) = crate::Encoder::new(
        hw.clone(),
        desc,
        crate::EncoderOptions {
            backend: crate::EncoderBackend::Hardware,
            codec: crate::VideoCodec::H264,
            bitrate: 24_000_000,
            peak_bitrate: Some(36_000_000),
            frame_rate: [60, 1],
            gop_frames: 65_535,
            alpha: crate::AlphaMode::Opaque,
            ..Default::default()
        },
    ) else {
        return;
    };
    let mut dec = crate::Decoder::new(
        hw.clone(),
        crate::DecoderOptions {
            backend: crate::DecoderBackend::D3d11,
            codec: crate::VideoCodec::H264,
            ..Default::default()
        },
    )
    .unwrap();

    let upload = |color: [u8; 4]| {
        let mut pixels = Vec::with_capacity(1920 * 1080 * 4);
        for _ in 0..(1920 * 1080) {
            pixels.extend_from_slice(&color);
        }
        hw.upload(PixelFormat::Bgra8, [1920, 1080], &pixels, 1920 * 4)
            .unwrap()
    };
    let wait = || crate::Wait {
        deadline: Instant::now() + Duration::from_secs(2),
        cancellation: &cancellation,
    };

    // Active IDR + P-frame, then Background tier drop + settle MaxQP, then
    // Active promotion with mid-generation forced IDR + decode_discard + delta.
    let colors = [
        [30, 140, 210, 255],
        [200, 70, 50, 255],
        [45, 190, 95, 255],
        [180, 160, 40, 255],
        [90, 80, 210, 255],
        [210, 110, 160, 255],
    ];
    for (index, color) in colors.into_iter().enumerate() {
        match index {
            2 => {
                enc.set_bitrate(2_000_000, Some(3_000_000)).unwrap();
                enc.set_max_qp(Some(20)).unwrap();
            }
            4 => {
                enc.set_bitrate(24_000_000, Some(36_000_000)).unwrap();
                enc.set_max_qp(None).unwrap();
                enc.request_keyframe();
            }
            _ => {}
        }
        let image = upload(color);
        let packet = enc
            .encode(
                &image,
                crate::FrameTiming {
                    timestamp_100ns: (index as i64) * 166_667,
                    duration_100ns: 166_667,
                },
                wait(),
            )
            .unwrap();
        assert_eq!(packet.is_keyframe(), index == 0 || index == 4);
        if index == 3 {
            dec.decode_discard(&packet, wait()).unwrap();
        } else {
            let decoded = dec.decode_native(&packet, wait()).unwrap();
            assert_eq!(decoded.image().format(), PixelFormat::Nv12);
            assert_eq!(decoded.sequence(), (index + 1) as u64);
        }
    }
}
