use crate::Arguments;
use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, DevicePolicy, Image, PixelFormat};
use anyremote_windows_video::{
    Cancellation, Decoder, Encoder, FrameTiming, StreamDescription, Wait,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn pattern(size: [u32; 2], frame: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(size[0] as usize * size[1] as usize * 4);
    for y in 0..size[1] {
        for x in 0..size[0] {
            let alpha = match frame % 6 {
                2 if (x < 7 && y < 9) || (x + 9 >= size[0] && y + 7 >= size[1]) => {
                    [0, 64, 128, 255][((x + y) % 4) as usize]
                }
                3 => [0, 64, 128, 255][((x / 32) % 4) as usize],
                _ => 255,
            };
            let color = match frame % 6 {
                0 => [0; 3],
                1 => [255; 3],
                _ => [
                    32 + ((x / 64 + frame) % 2) * 128,
                    32 + (y / 32 % 2) * 128,
                    80 + frame % 4 * 16,
                ],
            };
            pixels.extend(color.map(|c| (c * alpha / 255) as u8));
            pixels.push(alpha as u8);
        }
    }
    pixels
}

fn cropped_upload(device: &std::sync::Arc<Device>, size: [u32; 2], pixels: &[u8]) -> Result<Image> {
    let storage = [size[0] + 7, size[1] + 9];
    let mut padded = vec![0x73; storage[0] as usize * storage[1] as usize * 4];
    for y in 0..size[1] as usize {
        let start = ((y + 5) * storage[0] as usize + 3) * 4;
        let row = size[0] as usize * 4;
        padded[start..start + row].copy_from_slice(&pixels[y * row..(y + 1) * row]);
    }
    let image = device.upload(PixelFormat::Bgra8, storage, &padded, storage[0] * 4)?;
    let crop = image.crop([3, 5], size)?;
    ensure!(
        crop.readback()? == pixels,
        "GPU crop/upload lost source pixels"
    );
    Ok(crop)
}

fn compare(expected: &[u8], actual: &[u8], flash: bool) -> Result<f64> {
    ensure!(
        actual.len() == expected.len(),
        "decoded visible size mismatch"
    );
    let mut sum = 0.0;
    for (a, b) in expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0)
    {
        ensure!(a[3] == b[3], "decoded alpha differs: {} != {}", a[3], b[3]);
        for channel in 0..3 {
            let d = f64::from(a[channel]) - f64::from(b[channel]);
            sum += d * d;
            if flash {
                ensure!(d.abs() <= 12.0, "stale or incorrect black/white frame");
            }
        }
    }
    let mse = sum / (expected.len() / 4 * 3) as f64;
    ensure!(
        mse < 40.0,
        "color MSE {mse} exceeds this test pattern's bound"
    );
    Ok(mse)
}

fn nal_types(data: &[u8]) -> Vec<u8> {
    let mut kinds = Vec::new();
    let mut offset = 0;
    while offset + 3 < data.len() {
        let prefix = if data[offset..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[offset..].starts_with(&[0, 0, 1]) {
            3
        } else {
            offset += 1;
            continue;
        };
        if let Some(byte) = data.get(offset + prefix) {
            kinds.push(byte & 31);
        }
        offset += prefix;
    }
    kinds
}

pub fn run(args: &Arguments) -> Result<Value> {
    let device = Device::new(DevicePolicy::Hardware)?;
    let cancellation = Cancellation::new()?;
    let sizes = [[640, 360], [641, 361], [1001, 1001], [640, 360]];
    let mut description = StreamDescription {
        stream_id: 1,
        generation: 1,
        size: sizes[0],
    };
    let mut encoder = Encoder::new(device.clone(), description, args.encoder_options())?;
    let mut decoder = Decoder::new(device.clone(), args.decoder_options())?;
    let mut records = Vec::new();
    let mut retained: Option<(Image, Vec<u8>)> = None;
    for (generation, size) in sizes.into_iter().enumerate() {
        description = StreamDescription {
            stream_id: 1,
            generation: generation as u64 + 1,
            size,
        };
        if generation != 0 {
            encoder.reconfigure(description, args.encoder_options())?;
        }
        for frame in 0..12 {
            let pixels = pattern(size, frame);
            let image = cropped_upload(&device, size, &pixels)?;
            if frame == 6 {
                encoder.request_keyframe();
            }
            let timing = FrameTiming {
                timestamp_100ns: (generation as i64 * 12 + i64::from(frame)) * 166_667,
                duration_100ns: 166_667,
            };
            let start = Instant::now();
            let packet = encoder
                .encode(
                    &image,
                    timing,
                    Wait {
                        deadline: start + Duration::from_secs(5),
                        cancellation: &cancellation,
                    },
                )
                .with_context(|| {
                    format!(
                        "encode generation={} frame={frame} size={size:?}",
                        generation + 1
                    )
                })?;
            let encoded_us = start.elapsed().as_micros();
            ensure!(
                packet.timing().timestamp_100ns == timing.timestamp_100ns,
                "encoder reordered timestamps"
            );
            let nals = nal_types(packet.data());
            if frame == 0 || frame == 6 {
                ensure!(
                    packet.is_keyframe() && nals.contains(&5),
                    "requested independent frame lacks IDR"
                );
            }
            if frame == 0 {
                ensure!(
                    nals.contains(&7) && nals.contains(&8),
                    "new generation lacks SPS/PPS"
                );
            }
            let decoded = decoder
                .decode(
                    &packet,
                    Wait {
                        deadline: Instant::now() + Duration::from_secs(5),
                        cancellation: &cancellation,
                    },
                )
                .with_context(|| {
                    format!(
                        "decode generation={} frame={frame} size={size:?}",
                        generation + 1
                    )
                })?;
            let decoded_us = start.elapsed().as_micros() - encoded_us;
            ensure!(
                decoded.image().size() == size,
                "decoder exposed coded padding"
            );
            ensure!(
                decoded.timing().timestamp_100ns == timing.timestamp_100ns,
                "decoder reordered timestamps"
            );
            let actual = decoded.image().readback()?;
            let mse = compare(&pixels, &actual, frame % 6 <= 1).with_context(|| {
                format!(
                    "pixels generation={} frame={frame} size={size:?}",
                    generation + 1
                )
            })?;
            if let Some((old, bytes)) = &retained {
                ensure!(
                    old.readback()? == *bytes,
                    "decoder recycled a retained image"
                );
            }
            retained = Some((decoded.image().clone(), actual));
            records.push(json!({"generation":generation+1,"frame":frame,"size":size,"sequence":packet.sequence(),"keyframe":packet.is_keyframe(),"nals":nals,"bytes":packet.data().len(),"rgb_mse":mse,"encode_us":encoded_us,"decode_us":decoded_us}));
        }
    }
    let encoder_backend = encoder.backend_name().to_owned();
    drop(decoder);
    drop(encoder);
    if let Some((image, bytes)) = retained {
        ensure!(image.readback()? == bytes, "image did not outlive codecs");
    }
    Ok(
        json!({"passed":true,"device":format!("{:?}",device.kind()),"encoder_backend":encoder_backend,"encoder_policy":if args.software {"Software"} else {"Hardware"},"decoder_policy":if args.software {"Software"} else {"D3d11"},"frames":records,"retained_output":true,"first_frame_without_drain":true}),
    )
}
