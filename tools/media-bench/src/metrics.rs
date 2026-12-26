//! Objective visual quality, video smoothness, and audio continuity metrics.

use crate::workload::Roi;
use serde::Serialize;

/// Compute RGB PSNR (dB) between two BGRA8 buffers inside an optional ROI.
/// Returns `99.0` for bit-exact frames.
pub fn psnr_bgra(reference: &[u8], decoded: &[u8], size: [u32; 2], roi: Option<Roi>) -> f64 {
    let [w, h] = size;
    let roi = roi.unwrap_or(Roi { x: 0, y: 0, w, h });
    let x1 = roi.x.saturating_add(roi.w).min(w);
    let y1 = roi.y.saturating_add(roi.h).min(h);
    let mut sse = 0u64;
    let mut samples = 0u64;
    for y in roi.y..y1 {
        let row = y as usize * w as usize * 4;
        for x in roi.x..x1 {
            let idx = row + x as usize * 4;
            for ch in 0..3 {
                let diff = i32::from(reference[idx + ch]) - i32::from(decoded[idx + ch]);
                sse += (diff * diff) as u64;
            }
            samples += 3;
        }
    }
    if samples == 0 || sse == 0 {
        return 99.0;
    }
    let mse = sse as f64 / samples as f64;
    10.0 * ((255.0 * 255.0) / mse).log10()
}

pub fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Clone, Debug, Serialize)]
pub struct TerminalQualityReport {
    pub profile: String,
    pub codec: String,
    pub background_static_psnr_db: f64,
    pub promoted_static_psnr_db: f64,
    pub promoted_blue_link_psnr_db: f64,
    pub resize_popup_succeeded: bool,
    pub scroll_min_psnr_db: f64,
    pub scroll_mean_psnr_db: f64,
    pub active_idr_bytes: usize,
    pub codec_fallbacks: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct VideoRunReport {
    pub codec: String,
    pub transport: String,
    pub frames_generated: u64,
    pub frames_delivered: u64,
    pub delivered_fps: f64,
    pub dropped_frames: u64,
    pub idr_count: u64,
    pub codec_fallbacks: u64,
    pub e2e_p50_ms: f64,
    pub e2e_p95_ms: f64,
    pub e2e_p99_ms: f64,
    pub e2e_max_ms: f64,
    pub gap_p95_ms: f64,
    pub gap_max_ms: f64,
    pub hitches_gt_33ms: u64,
    pub hitches_gt_50ms: u64,
    pub stalls_gt_100ms: u64,
    pub psnr_min_db: f64,
    pub psnr_mean_db: f64,
    pub wire_mbps: f64,
    pub rate_scale_min_pct: u8,
    pub rate_scale_avg_pct: f64,
    pub rate_backoffs: u64,
    pub quic_rtt_ms: u64,
    pub quic_cwnd_kb: u64,
    pub quic_lost_pct: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AudioRunReport {
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub lost_packets: u64,
    pub lost_pct: f64,
    pub skipped_reorder: u64,
    pub plc_frames: u64,
    pub gap_resets: u64,
    pub underruns: u64,
    pub silence_fill_ms: f64,
    pub max_silence_gap_ms: f64,
    pub overrun_dropped_ms: f64,
    pub waveform_glitches: u64,
    pub buf_min_ms: u32,
    pub buf_p50_ms: u32,
    pub buf_p95_ms: u32,
    pub buf_max_ms: u32,
    pub final_target_ms: u32,
}

/// Analyze rendered 48 kHz stereo PCM (`440 Hz` L, `660 Hz` R, `amp = 12_000`)
/// after initial startup ramp to detect every audible click/pop/phase-skip and
/// contiguous silence dropout.
pub fn analyze_rendered_audio(pcm: &[i16]) -> (u64, f64) {
    // Skip first 100 ms (startup fade) and last 50 ms (teardown).
    let start_frame = 4_800usize;
    let total_frames = pcm.len() / 2;
    if total_frames <= start_frame + 2_400 {
        return (0, 0.0);
    }
    let end_frame = total_frames - 2_400;
    // Theoretical max adjacent delta for 660 Hz @ 48 kHz, amp=12_000 is ~1_037.
    // Even with 1.02x micro-resampling + Opus coding error, clean audio stays
    // well under 2_400; clicks/phase jumps/underrun edges exceed 2_600.
    const GLITCH_DELTA: i32 = 2_600;
    const SILENCE_AMP: i16 = 24;

    let mut glitches = 0u64;
    let mut cur_silence_frames = 0u64;
    let mut max_silence_frames = 0u64;
    let mut cooldown = 0usize;

    for frame in (start_frame + 1)..end_frame {
        let idx = frame * 2;
        let prev = (frame - 1) * 2;
        let dl = (i32::from(pcm[idx]) - i32::from(pcm[prev])).abs();
        let dr = (i32::from(pcm[idx + 1]) - i32::from(pcm[prev + 1])).abs();
        if cooldown > 0 {
            cooldown -= 1;
        } else if dl > GLITCH_DELTA || dr > GLITCH_DELTA {
            glitches += 1;
            // Debounce one discontinuity over 2 ms so a single drop edge counts once.
            cooldown = 96;
        }

        if pcm[idx].abs() <= SILENCE_AMP && pcm[idx + 1].abs() <= SILENCE_AMP {
            cur_silence_frames += 1;
            if cur_silence_frames > max_silence_frames {
                max_silence_frames = cur_silence_frames;
            }
        } else {
            cur_silence_frames = 0;
        }
    }
    // Note: clean 440/660 Hz waves cross zero together for at most ~2 samples;
    // any contiguous silence >= 2 ms (96 frames) is a genuine audible dropout.
    let max_silence_ms = if max_silence_frames >= 96 {
        max_silence_frames as f64 / 48.0
    } else {
        0.0
    };
    (glitches, max_silence_ms)
}
