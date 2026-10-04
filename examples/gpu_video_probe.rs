use anyhow::{Result, ensure};
use anyremote_probe::{
    gpu_video::{Device, EncoderInput},
    video_codec::{self, Decoder, Encoder},
};
use clap::Parser;
use serde_json::json;
use std::time::Instant;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = 641)]
    width: u32,
    #[arg(long, default_value_t = 361)]
    height: u32,
    #[arg(long, default_value_t = 10)]
    frames: u32,
    #[arg(long)]
    sparse_alpha: bool,
    #[arg(long)]
    mixed_alpha: bool,
    /// Alternate full black/white frames to catch stale processor output.
    #[arg(long)]
    flash: bool,
}
fn main() -> Result<()> {
    let a = Args::parse();
    ensure!((1..=300).contains(&a.frames), "Invalid frame count");
    let size = video_codec::coded_size(a.width, a.height)?;
    let device = Device::new()?;
    let mut encoder = Encoder::with_gpu(size, 12_000_000, 18, device.clone())?;
    let mut decoder = Decoder::new(size)?;
    let mut reference = Decoder::with_hardware(size, false)?;
    let converter = EncoderInput::new(device.clone(), size)?;
    let mut records = Vec::new();
    for frame in 0..a.frames {
        let mut pixels = Vec::with_capacity((a.width * a.height * 4) as usize);
        let mut alphas = Vec::with_capacity((a.width * a.height) as usize);
        for y in 0..a.height {
            for x in 0..a.width {
                let alpha = if a.flash || a.mixed_alpha && frame % 3 == 0 {
                    255
                } else if (a.mixed_alpha && frame % 3 == 1) || (!a.mixed_alpha && a.sparse_alpha) {
                    if x < 7 && y < 9
                        || x > a.width.saturating_sub(9) && y > a.height.saturating_sub(7)
                    {
                        [0u32, 64, 128, 255][((x + y + frame) % 4) as usize]
                    } else {
                        255
                    }
                } else {
                    [0u32, 64, 128, 255][((x / 32) % 4) as usize]
                };
                let c = if a.flash {
                    [if frame % 2 == 0 { 255 } else { 0 }; 3]
                } else {
                    [
                        32 + ((x / 64 + frame) % 2) * 128,
                        32 + (y / 32 % 2) * 128,
                        80 + frame % 4 * 16,
                    ]
                };
                pixels.extend(c.map(|v| (v * alpha / 255) as u8));
                pixels.push(alpha as u8);
                alphas.push(alpha as u8);
            }
        }
        let uploaded = device.upload(
            &pixels,
            [a.width, a.height],
            DXGI_FORMAT_B8G8R8A8_UNORM,
            a.width * 4,
        )?;
        let start = Instant::now();
        let (nv12, alpha) = converter.prepare(&uploaded)?;
        ensure!(
            alpha
                .full([a.width, a.height])?
                .unwrap_or_else(|| vec![255; alphas.len()])
                == alphas,
            "GPU alpha differs"
        );
        let prepared = start.elapsed().as_micros();
        let (layout, n, wire) = alpha.encode([a.width, a.height])?;
        let alpha =
            anyremote_probe::video_alpha::Alpha::decode(layout, n, &wire, [a.width, a.height])?;
        let time = frame as i64 * 166667;
        let encoded = encoder.encode_gpu(&nv12, time)?;
        let encoded_at = start.elapsed().as_micros();
        let decoded = decoder.decode_image(&encoded, time, [a.width, a.height], &alpha)?;
        ensure!(
            matches!(decoded, anyremote_probe::gpu_video::Pixels::Gpu(_)),
            "Decoder surface fallback: {:?}",
            decoder.fallback
        );
        let decoded_at = start.elapsed().as_micros();
        let bgra = decoded.read()?;
        let reference_nv12 = reference.decode(&encoded, time)?;
        let reference_bgra =
            video_codec::from_nv12(&reference_nv12, a.width, a.height, size, Some(&alphas))?;
        let reference_mse = bgra
            .iter()
            .zip(&reference_bgra)
            .enumerate()
            .filter(|(i, _)| i % 4 != 3)
            .map(|(_, (&a, &b))| {
                let d = a as f64 - b as f64;
                d * d
            })
            .sum::<f64>()
            / (a.width as f64 * a.height as f64 * 3.0);
        ensure!(
            reference_mse < 2.0,
            "GPU conversion disagrees with BT.709 CPU reference: {reference_mse}"
        );
        let mse = pixels
            .iter()
            .zip(bgra.iter())
            .enumerate()
            .filter(|(i, _)| i % 4 != 3)
            .map(|(_, (&a, &b))| {
                let d = a as f64 - b as f64;
                d * d
            })
            .sum::<f64>()
            / (a.width as f64 * a.height as f64 * 3.0);
        ensure!(mse < 40.0, "GPU color mismatch: {mse}");
        for (p, &alpha) in bgra.as_chunks::<4>().0.iter().zip(&alphas) {
            ensure!(p[3] == alpha, "Output alpha differs");
        }
        records.push(json!({"frame":frame,"alpha_layout":layout,"alpha_raw_bytes":n,"alpha_wire_bytes":wire.len(),"prepare_us":prepared,"encode_us":encoded_at-prepared,"decode_us":decoded_at-encoded_at,"verification_us":start.elapsed().as_micros()-decoded_at,"gpu_reference_mse":reference_mse,"mse":mse,"bytes":encoded.len()}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"passed":true,"width":a.width,"height":a.height,"encoder":encoder.backend,"decoder":decoder.backend,"records":records})
        )?
    );
    Ok(())
}
