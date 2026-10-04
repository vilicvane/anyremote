//! Deterministic codec-only cost/size comparison; no device or end-to-end latency claim.
#[path = "../src/audio_codec.rs"]
mod audio_codec;
#[path = "../src/audio_wire.rs"]
mod audio_wire;
use anyhow::Result;
use audio_wire::{Packet, Profile};
use std::time::Instant;
fn percentile(values: &mut [u128], percent: usize) -> u128 {
    values.sort_unstable();
    values[(values.len() - 1) * percent / 100]
}
fn main() -> Result<()> {
    let mut results = Vec::new();
    for profile in [Profile::Pcm, Profile::Opus5, Profile::Opus10] {
        let mut encoder = audio_codec::Encoder::new(profile)?;
        let mut decoder = audio_codec::Decoder::new(profile)?;
        let mut encode = Vec::new();
        let mut decode = Vec::new();
        let mut payload = 0;
        let mut wire = 0;
        let mut count = 0;
        for first in (0..240_000).step_by(480) {
            let pcm = (first..first + 480)
                .flat_map(|i| {
                    let t = i as f64 / 48000.0;
                    let left = (7000.0 * (t * 440.0 * std::f64::consts::TAU).sin()
                        + 1500.0 * (t * 3700.0 * std::f64::consts::TAU).sin())
                        as i16;
                    let right = (7000.0 * (t * 880.0 * std::f64::consts::TAU).sin()) as i16;
                    [left, right].into_iter().flat_map(i16::to_le_bytes)
                })
                .collect();
            let packet = Packet {
                first_frame: first,
                qpc_100ns: first * 10000000 / 48000,
                flags: 0,
                pcm,
            };
            let at = Instant::now();
            let packets = encoder.push(packet, 1)?;
            encode.push(at.elapsed().as_micros());
            for p in packets {
                payload += p.data.len();
                wire += p.wire_bytes();
                count += 1;
                let at = Instant::now();
                let _ = decoder.decode(p)?;
                decode.push(at.elapsed().as_micros());
            }
        }
        results.push(serde_json::json!({"profile":profile,"duration_seconds":5,"packets":count,"payload_kbps":payload as f64*8.0/5000.0,"packetized_kbps":wire as f64*8.0/5000.0,"lookahead_ms":encoder.lookahead as f64/48.0,"encode_per_10ms_input_p50_us":percentile(&mut encode,50),"encode_per_10ms_input_p95_us":percentile(&mut encode,95),"decode_per_packet_p50_us":percentile(&mut decode,50),"decode_per_packet_p95_us":percentile(&mut decode,95)}));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &serde_json::json!({"opus_version":opus::version(),"scope":"codec only; deterministic stereo tones; no network or device", "results":results})
        )?
    );
    Ok(())
}
