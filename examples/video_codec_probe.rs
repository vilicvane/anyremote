use anyhow::{Result, ensure};
use anyremote_probe::video_codec::{self, Decoder, Encoder};
use clap::Parser;
use serde_json::json;
use std::time::Instant;
use std::{fs::File, io::BufReader, path::PathBuf};
#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = 640)]
    width: u32,
    #[arg(long, default_value_t = 360)]
    height: u32,
    #[arg(long, default_value_t = 30)]
    frames: u32,
    #[arg(long, default_value_t = 12_000_000)]
    bitrate: u32,
    #[arg(long)]
    software: bool,
    #[arg(long)]
    software_decode: bool,
    #[arg(long, default_value_t = 0)]
    qp: u8,
    /// Optional representative RGBA/RGB test image, cycled horizontally per frame.
    #[arg(long)]
    image: Option<PathBuf>,
    #[arg(long)]
    save_first: Option<PathBuf>,
}
fn main() -> Result<()> {
    let mut args = Args::parse();
    let source = if let Some(path) = &args.image {
        let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info()?;
        video_codec::coded_size(reader.info().width, reader.info().height)?;
        let mut bytes = vec![
            0;
            reader
                .output_buffer_size()
                .ok_or_else(|| anyhow::anyhow!("Image too large"))?
        ];
        let info = reader.next_frame(&mut bytes)?;
        args.width = info.width;
        args.height = info.height;
        let mut pixels = Vec::with_capacity(args.width as usize * args.height as usize * 4);
        match info.color_type {
            png::ColorType::Rgba => {
                for p in bytes[..info.buffer_size()].as_chunks::<4>().0 {
                    pixels.extend([p[2], p[1], p[0], p[3]]);
                }
            }
            png::ColorType::Rgb => {
                for p in bytes[..info.buffer_size()].as_chunks::<3>().0 {
                    pixels.extend([p[2], p[1], p[0], 255]);
                }
            }
            _ => anyhow::bail!("Use an RGB/RGBA image"),
        }
        Some(pixels)
    } else {
        None
    };
    ensure!((1..=300).contains(&args.frames), "Frames outside bound");
    let size = video_codec::coded_size(args.width, args.height)?;
    let mut encoder = Encoder::with_quality(size, args.bitrate, !args.software, args.qp)?;
    let mut decoder = Decoder::with_hardware(size, !args.software_decode)?;
    let mut records = vec![];
    for frame in 0..args.frames {
        let mut bgra = vec![0; args.width as usize * args.height as usize * 4];
        for y in 0..args.height {
            for x in 0..args.width {
                let value = if x / 80 == frame % 8 { 192 } else { 32 };
                let at = ((y * args.width + x) * 4) as usize;
                bgra[at..at + 4].copy_from_slice(&[
                    value,
                    ((y / 32) % 2 * 128 + 32) as u8,
                    ((x / 32) % 2 * 128 + 32) as u8,
                    255,
                ]);
            }
        }
        if let Some(source) = &source {
            for y in 0..args.height as usize {
                for x in 0..args.width as usize {
                    let a = (y * args.width as usize
                        + (x + frame as usize * 8) % args.width as usize)
                        * 4;
                    let b = (y * args.width as usize + x) * 4;
                    bgra[b..b + 4].copy_from_slice(&source[a..a + 4]);
                }
            }
        }
        let begin = Instant::now();
        let nv12 = video_codec::to_nv12(&bgra, args.width, args.height, size)?;
        let converted = begin.elapsed().as_micros();
        let time = frame as i64 * 10_000_000 / 30;
        let encoded = encoder.encode(&nv12, time)?;
        let enc_done = begin.elapsed().as_micros();
        let decoded = decoder.decode(&encoded, time)?;
        let dec_done = begin.elapsed().as_micros();
        let pixels = video_codec::from_nv12(&decoded, args.width, args.height, size, None)?;
        let done = begin.elapsed().as_micros();
        if frame == 0
            && let Some(path) = &args.save_first
        {
            let mut encoder = png::Encoder::new(File::create(path)?, args.width, args.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut rgba = pixels.clone();
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2);
            }
            encoder.write_header()?.write_image_data(&rgba)?;
        }
        let mse = bgra
            .iter()
            .zip(&pixels)
            .enumerate()
            .filter(|(i, _)| i % 4 != 3)
            .map(|(_, (&a, &b))| {
                let d = f64::from(a) - f64::from(b);
                d * d
            })
            .sum::<f64>()
            / (args.width as f64 * args.height as f64 * 3.0);
        ensure!(
            mse < 300.0 || source.is_some(),
            "Decoded color/frame mismatch: MSE={mse}"
        );
        records.push(json!({"frame":frame,"bytes":encoded.len(),"rgb_to_nv12_us":converted,"encode_us":enc_done-converted,"decode_us":dec_done-enc_done,"nv12_to_rgb_us":done-dec_done,"mse":mse,"nals":video_codec::nal_types(&encoded)}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"backend":encoder.backend,"decoder_backend":decoder.backend,"decoder_fallback":decoder.fallback,"width":args.width,"height":args.height,"coded_size":size,"bitrate":args.bitrate,"qp":args.qp,"frames":records,"passed":true})
        )?
    );
    Ok(())
}
