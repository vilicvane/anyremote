use anyhow::{Result, ensure};
use anyremote_probe::video_codec::{self, Decoder, Encoder};
use clap::Parser;
use serde_json::json;
use std::time::Instant;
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
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!((1..=300).contains(&args.frames), "Frames outside bound");
    let size = video_codec::coded_size(args.width, args.height)?;
    let mut encoder = Encoder::new(size, args.bitrate, !args.software)?;
    let mut decoder = Decoder::new(size)?;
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
        ensure!(mse < 300.0, "Decoded color/frame mismatch: MSE={mse}");
        records.push(json!({"frame":frame,"bytes":encoded.len(),"rgb_to_nv12_us":converted,"encode_us":enc_done-converted,"decode_us":dec_done-enc_done,"nv12_to_rgb_us":done-dec_done,"mse":mse,"nals":video_codec::nal_types(&encoded)}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"backend":encoder.backend,"width":args.width,"height":args.height,"coded_size":size,"bitrate":args.bitrate,"frames":records,"passed":true})
        )?
    );
    Ok(())
}
