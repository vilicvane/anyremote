//! Realistic high-DPI terminal text, 60 FPS motion video, and 48 kHz audio workloads.

/// A region of interest `[x, y, w, h]` inside a BGRA frame.
#[derive(Clone, Copy, Debug)]
pub struct Roi {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Deterministic high-DPI terminal scene matching real Windows Terminal usage:
/// - Dark `#1E1E1E` background
/// - Dense crisp 1–2 px high-contrast white text (`#DCDCDC`)
/// - Saturated thin blue underlined file URLs (`#4B8BFF`, chroma-subsampling stress)
/// - Green/amber status tokens
/// - Animating bottom progress bar (`frame_idx` moves smoothly)
pub struct TerminalScene {
    pub size: [u32; 2],
    pub upper_static_roi: Roi,
    pub blue_link_roi: Roi,
    base_bgra: Vec<u8>,
}

impl TerminalScene {
    pub fn new(size: [u32; 2]) -> Self {
        let [w, h] = size;
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        fill_rect(&mut bgra, size, 0, 0, w, h, [0x1E, 0x1E, 0x1E, 0xFF]);

        // Draw 38 lines of crisp 1px-stroke bitmap glyphs across the upper 80%.
        let line_h = 34u32;
        let blue_start_y = 6 * line_h;
        let blue_end_y = 14 * line_h;
        for row in 0..((h.saturating_sub(180)) / line_h) {
            let y = 24 + row * line_h;
            let is_link_row = (6..14).contains(&row);
            // White prompt & log prefix
            draw_glyph_run(
                &mut bgra,
                size,
                28,
                y,
                w.min(480),
                row * 17 + 3,
                [0xDC, 0xDC, 0xDC, 0xFF],
                false,
            );
            // Blue underlined clickable file path (exact visual stress from screenshot!)
            if is_link_row {
                draw_glyph_run(
                    &mut bgra,
                    size,
                    500,
                    y,
                    w.saturating_sub(900).min(1400),
                    row * 31 + 11,
                    [0xFF, 0x8B, 0x4B, 0xFF], // BGRA for RGB(0x4B, 0x8B, 0xFF)
                    true,
                );
            } else {
                draw_glyph_run(
                    &mut bgra,
                    size,
                    500,
                    y,
                    w.saturating_sub(620).min(1700),
                    row * 29 + 7,
                    if row % 5 == 0 {
                        [0x90, 0xE0, 0x70, 0xFF]
                    } else {
                        [0xD8, 0xD8, 0xD8, 0xFF]
                    },
                    false,
                );
            }
        }
        // Horizontal separator above status bar
        let sep_y = h.saturating_sub(130);
        fill_rect(&mut bgra, size, 24, sep_y, w.saturating_sub(48), 2, [0x50, 0x50, 0x50, 0xFF]);

        Self {
            size,
            upper_static_roi: Roi {
                x: 24,
                y: 20,
                w: w.saturating_sub(48).min(2000),
                h: (h * 6 / 10).min(900),
            },
            blue_link_roi: Roi {
                x: 496,
                y: 24 + blue_start_y,
                w: w.saturating_sub(900).min(1400),
                h: (blue_end_y - blue_start_y).min(h.saturating_sub(24 + blue_start_y)),
            },
            base_bgra: bgra,
        }
    }

    /// Produce frame `index`: static upper text + animating bottom status bar,
    /// or vertically scrolled text when `scroll_px > 0`.
    pub fn render(&self, index: u32, scroll_px: u32) -> Vec<u8> {
        let [w, h] = self.size;
        let row_bytes = w as usize * 4;
        let mut out = if scroll_px == 0 {
            self.base_bgra.clone()
        } else {
            let mut scrolled = vec![0u8; self.base_bgra.len()];
            let content_h = h.saturating_sub(140) as usize;
            let shift = (scroll_px as usize) % content_h.max(1);
            for y in 0..content_h {
                let src_y = (y + shift) % content_h;
                scrolled[y * row_bytes..(y + 1) * row_bytes]
                    .copy_from_slice(&self.base_bgra[src_y * row_bytes..(src_y + 1) * row_bytes]);
            }
            scrolled[content_h * row_bytes..]
                .copy_from_slice(&self.base_bgra[content_h * row_bytes..]);
            scrolled
        };
        // Animate bottom status bar (identical to Claude/CLI spinner in screenshot).
        let status_y = h.saturating_sub(100);
        fill_rect(&mut out, self.size, 24, status_y, w.saturating_sub(48), 72, [0x1E, 0x1E, 0x1E, 0xFF]);
        let bar_x = 32 + ((index * 19) % w.saturating_sub(460).max(1));
        fill_rect(&mut out, self.size, bar_x, status_y + 8, 220, 12, [0xF0, 0xD0, 0x60, 0xFF]);
        draw_glyph_run(
            &mut out,
            self.size,
            32,
            status_y + 34,
            w.saturating_sub(80).min(1800),
            index.wrapping_mul(13) + 5,
            [0xEC, 0xEC, 0xEC, 0xFF],
            false,
        );
        out
    }
}

/// High-motion 60 FPS video workload with fine moving detail + scene cuts every
/// 120 frames (2.0 s) to stress VBV, MaxQP, rate control, and QUIC pacing.
pub struct MotionVideoGenerator {
    pub size: [u32; 2],
}

impl MotionVideoGenerator {
    pub fn new(size: [u32; 2]) -> Self {
        Self { size }
    }

    pub fn render(&self, frame_idx: u32) -> Vec<u8> {
        let [w, h] = self.size;
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        let scene = (frame_idx / 120) % 4;
        let t = frame_idx % 120;
        let scroll_x = (frame_idx * 11) % w;
        let scroll_y = (frame_idx * 7) % h;

        // Realistic smooth motion video background (moving color gradients,
        // soft diagonal waves, and distinct scene palettes with hard scene cuts
        // every 120 frames, without synthetic white-noise entropy).
        for y in 0..h {
            let row_off = y as usize * w as usize * 4;
            let sy = (y + scroll_y) % h;
            let gy = ((sy * 200) / h.max(1)) as u8;
            let wave_y = (((sy >> 4) & 31) as u8).wrapping_mul(3);
            for x in 0..w {
                let sx = (x + scroll_x) % w;
                let gx = ((sx * 200) / w.max(1)) as u8;
                let block = if ((sx >> 7) ^ (sy >> 7)) & 1 == 0 {
                    18u8
                } else {
                    0u8
                };
                let (b, g, r) = match scene {
                    0 => (
                        35u8.saturating_add(gx).saturating_add(block),
                        30u8.saturating_add(gy).saturating_add((t as u8) / 2),
                        45u8.saturating_add(wave_y).saturating_add(block),
                    ),
                    1 => (
                        40u8.saturating_add(wave_y),
                        35u8.saturating_add(gx).saturating_add(block),
                        220u8.saturating_sub(gy / 2),
                    ),
                    2 => (
                        215u8.saturating_sub(gx / 2),
                        45u8.saturating_add(wave_y).saturating_add(block),
                        40u8.saturating_add(gy),
                    ),
                    _ => (
                        50u8.saturating_add(gy / 2).saturating_add(block),
                        210u8.saturating_sub(gx / 2),
                        55u8.saturating_add(wave_y),
                    ),
                };
                let idx = row_off + x as usize * 4;
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 0xFF;
            }
        }

        // High-contrast moving UI card + crisp text overlay (HUD / subtitles).
        let card_x = 80 + ((frame_idx * 9) % w.saturating_sub(720).max(1));
        let card_y = 80 + ((frame_idx * 5) % h.saturating_sub(260).max(1));
        fill_rect(&mut bgra, self.size, card_x, card_y, 600, 140, [0x22, 0x22, 0x22, 0xFF]);
        draw_glyph_run(
            &mut bgra,
            self.size,
            card_x + 24,
            card_y + 28,
            550,
            frame_idx + 1,
            [0xF4, 0xF4, 0xF4, 0xFF],
            false,
        );
        draw_glyph_run(
            &mut bgra,
            self.size,
            card_x + 24,
            card_y + 78,
            550,
            frame_idx * 3 + 7,
            [0xFF, 0x90, 0x45, 0xFF],
            true,
        );
        bgra
    }
}

/// Generate one 10 ms (480 stereo frames at 48 kHz) continuous phase-locked
/// dual-tone test signal (`440 Hz` L, `660 Hz` R, amplitude `12_000`) for
/// objective audio glitch/underrun/SNR verification.
pub fn audio_tone_packet(start_frame: u64, frames: u32) -> anyremote_windows_audio::Packet {
    const AMP: f64 = 12_000.0;
    const SR: f64 = 48_000.0;
    let mut pcm = Vec::with_capacity(frames as usize * 4);
    for i in 0..u64::from(frames) {
        let pos = start_frame + i;
        let t = pos as f64 / SR;
        let l = (AMP * (std::f64::consts::TAU * 440.0 * t).sin()).round() as i16;
        let r = (AMP * (std::f64::consts::TAU * 660.0 * t).sin()).round() as i16;
        pcm.extend_from_slice(&l.to_le_bytes());
        pcm.extend_from_slice(&r.to_le_bytes());
    }
    anyremote_windows_audio::Packet {
        device_position: start_frame,
        qpc_100ns: 100_000 + start_frame * 10_000_000 / 48_000,
        timestamp_valid: true,
        frames,
        discontinuity: false,
        silent: false,
        pcm,
    }
}

fn fill_rect(bgra: &mut [u8], size: [u32; 2], x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) {
    let [sw, sh] = size;
    let x1 = x.saturating_add(w).min(sw);
    let y1 = y.saturating_add(h).min(sh);
    for py in y..y1 {
        let row = py as usize * sw as usize * 4;
        for px in x..x1 {
            let idx = row + px as usize * 4;
            bgra[idx..idx + 4].copy_from_slice(&color);
        }
    }
}

/// Render crisp synthetic 1–2 px stroke glyphs (matching high-DPI monospace text)
/// with optional 1 px underline.
#[allow(clippy::too_many_arguments)]
fn draw_glyph_run(
    bgra: &mut [u8],
    size: [u32; 2],
    x0: u32,
    y0: u32,
    max_w: u32,
    seed: u32,
    color: [u8; 4],
    underline: bool,
) {
    let cell_w = 12u32;
    let cell_h = 20u32;
    let count = max_w / cell_w;
    let mut state = seed.wrapping_mul(0x9E37_79B9) ^ 0x85EB_CA6B;
    for i in 0..count {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        // Word spaces every ~7 chars.
        if (i % 8) == 7 {
            continue;
        }
        let gx = x0 + i * cell_w;
        let pattern = (state >> 16) as u16;
        // 5x7 crisp glyph bitmap scaled 2x -> 10x14 (1–2 px thin strokes!).
        for row in 0..7u32 {
            let bits = ((pattern >> ((row * 2) % 12)) ^ (row as u16 * 5)) & 0x1F;
            for col in 0..5u32 {
                if (bits & (1 << col)) != 0 {
                    fill_rect(bgra, size, gx + col * 2, y0 + row * 2 + 2, 2, 2, color);
                }
            }
        }
    }
    if underline && max_w > 0 {
        fill_rect(bgra, size, x0, y0 + cell_h - 1, max_w, 1, color);
    }
}
