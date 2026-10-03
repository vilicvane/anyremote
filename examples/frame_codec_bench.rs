//! CPU-only codec comparison on actual captured pixels. No desktop input.
use anyhow::{Result, ensure};
use clap::Parser;
use std::{
    fs,
    io::{BufReader, Cursor},
    path::PathBuf,
    time::Instant,
};
#[derive(Parser)]
struct Args {
    #[arg(long)]
    image: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 30)]
    samples: usize,
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!((3..=300).contains(&args.samples), "sample bound");
    let mut decoder = png::Decoder::new(BufReader::new(fs::File::open(&args.image)?));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes)?;
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        _ => anyhow::bail!("RGB PNG required"),
    };
    let mut bgra = Vec::with_capacity(info.width as usize * info.height as usize * 4);
    for p in bytes[..info.buffer_size()].chunks_exact(channels) {
        bgra.extend_from_slice(&[p[2], p[1], p[0], if channels == 4 { p[3] } else { 255 }]);
    }
    let mut results = vec![];
    for compress in [false, true] {
        let mut encode = vec![];
        let mut decode = vec![];
        let mut wire_bytes = 0;
        for iteration in 0..args.samples + 2 {
            let mut wire = Vec::new();
            let began = Instant::now();
            let stats = anyremote_probe::frame_codec::write(&mut wire, &bgra, compress)?;
            let enc = began.elapsed().as_micros() as u64;
            let began = Instant::now();
            let decoded = anyremote_probe::frame_codec::read(&mut Cursor::new(&wire), bgra.len())?;
            let dec = began.elapsed().as_micros() as u64;
            ensure!(decoded == bgra, "lossless mismatch");
            wire_bytes = stats.wire_bytes;
            if iteration >= 2 {
                encode.push(enc);
                decode.push(dec);
            }
        }
        encode.sort();
        decode.sort();
        let n = encode.len();
        results.push(serde_json::json!({"codec":if compress{"lz4_or_raw"}else{"raw"},"raw_bytes":bgra.len(),"wire_bytes":wire_bytes,"ratio":bgra.len() as f64/wire_bytes as f64,"encode_p50_us":encode[n/2],"encode_p95_us":encode[(n*95/100).min(n-1)],"decode_p50_us":decode[n/2],"decode_p95_us":decode[(n*95/100).min(n-1)],"lossless_verified":true}));
    }
    let value = serde_json::json!({"width":info.width,"height":info.height,"samples":args.samples,"results":results,"scope":"CPU memory benchmark; excludes capture, socket transfer and presentation"});
    fs::write(args.out, serde_json::to_vec_pretty(&value)?)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
