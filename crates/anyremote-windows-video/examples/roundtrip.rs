//! Standalone generated-pixel round trip; no capture or remote session required.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use anyremote_windows_graphics::{Device, DevicePolicy, PixelFormat};
    use anyremote_windows_video::*;
    use std::time::{Duration, Instant};
    let software = match std::env::args().nth(1).as_deref() {
        None | Some("software") => true,
        Some("hardware") => false,
        _ => return Err("usage: roundtrip [software|hardware]".into()),
    };
    let device = Device::new(if software {
        DevicePolicy::Warp
    } else {
        DevicePolicy::Hardware
    })?;
    let description = StreamDescription {
        stream_id: 1,
        generation: 1,
        size: [321, 199],
    };
    let mut encoder = Encoder::new(
        device.clone(),
        description,
        EncoderOptions {
            backend: if software {
                EncoderBackend::Software
            } else {
                EncoderBackend::Hardware
            },
            ..Default::default()
        },
    )?;
    let mut decoder = Decoder::new(
        device.clone(),
        DecoderOptions {
            backend: if software {
                DecoderBackend::Software
            } else {
                DecoderBackend::D3d11
            },
            ..Default::default()
        },
    )?;
    let mut pixels = vec![0; 321 * 199 * 4];
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&[32, 64, 96, 128]);
    }
    let image = device.upload(PixelFormat::Bgra8, description.size, &pixels, 321 * 4)?;
    let cancel = Cancellation::new()?;
    let wait = || Wait {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: &cancel,
    };
    let packet = encoder.encode(
        &image,
        FrameTiming {
            timestamp_100ns: 0,
            duration_100ns: 166_667,
        },
        wait(),
    )?;
    let frame = decoder.decode(&packet, wait())?;
    let output = frame.image().readback()?;
    if output
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] != 128)
    {
        return Err("alpha did not round trip exactly".into());
    }
    println!(
        "encoder={} decoder={} size={:?} keyframe={} packet_bytes={} first_pixel={:?}",
        encoder.backend_name(),
        decoder.backend_name().unwrap_or("uninitialized"),
        frame.image().size(),
        packet.is_keyframe(),
        packet.payload_len(),
        &output[..4]
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This example requires Windows Media Foundation.");
}
