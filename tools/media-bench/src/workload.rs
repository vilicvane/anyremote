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
        fill_rect(
            &mut bgra,
            size,
            24,
            sep_y,
            w.saturating_sub(48),
            2,
            [0x50, 0x50, 0x50, 0xFF],
        );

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
        fill_rect(
            &mut out,
            self.size,
            24,
            status_y,
            w.saturating_sub(48),
            72,
            [0x1E, 0x1E, 0x1E, 0xFF],
        );
        let bar_x = 32 + ((index * 19) % w.saturating_sub(460).max(1));
        fill_rect(
            &mut out,
            self.size,
            bar_x,
            status_y + 8,
            220,
            12,
            [0xF0, 0xD0, 0x60, 0xFF],
        );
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
        fill_rect(
            &mut bgra,
            self.size,
            card_x,
            card_y,
            600,
            140,
            [0x22, 0x22, 0x22, 0xFF],
        );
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

/// Realistic 5-column photographic masonry feed scrolling at 60 FPS (modeled on
/// Xiaohongshu / Pinterest at 2880x1824): static dark sidebar & search header,
/// plus 5 columns of high-detail photographic cards scrolling vertically at
/// brisk touchpad velocity so brand-new photo content enters every frame.
pub struct PhotoMasonryScrollGenerator {
    pub size: [u32; 2],
    sidebar_w: u32,
    header_h: u32,
    strip_h: u32,
    strip_bgra: Vec<u8>,
    chrome_bgra: Vec<u8>,
}

impl PhotoMasonryScrollGenerator {
    pub fn new(size: [u32; 2]) -> Self {
        let [w, h] = size;
        let sidebar_w = (w * 12 / 100).clamp(160, 360);
        let header_h = (h * 9 / 100).clamp(96, 176);
        let strip_h = 4096u32;

        // Static app chrome (left nav + top search bar).
        let mut chrome_bgra = vec![0u8; w as usize * h as usize * 4];
        fill_rect(&mut chrome_bgra, size, 0, 0, w, h, [0x14, 0x14, 0x14, 0xFF]);
        // Brand pill + nav items on left sidebar.
        fill_rect(
            &mut chrome_bgra,
            size,
            28,
            32,
            92,
            38,
            [0x3B, 0x24, 0xFF, 0xFF],
        );
        for row in 0..8u32 {
            let y = 128 + row * 72;
            if y + 40 < h {
                fill_rect(
                    &mut chrome_bgra,
                    size,
                    28,
                    y,
                    28,
                    28,
                    [0x60, 0x60, 0x60, 0xFF],
                );
                draw_glyph_run(
                    &mut chrome_bgra,
                    size,
                    72,
                    y + 4,
                    sidebar_w.saturating_sub(96),
                    row * 19 + 3,
                    [0xDC, 0xDC, 0xDC, 0xFF],
                    false,
                );
            }
        }
        // Top search bar pill.
        let search_w = w.saturating_sub(sidebar_w + 240).min(1200);
        let search_x = sidebar_w + (w.saturating_sub(sidebar_w + search_w)) / 2;
        fill_rect(
            &mut chrome_bgra,
            size,
            search_x,
            26,
            search_w,
            54,
            [0x26, 0x26, 0x26, 0xFF],
        );
        draw_glyph_run(
            &mut chrome_bgra,
            size,
            search_x + 36,
            42,
            search_w.saturating_sub(72).min(600),
            91,
            [0xB0, 0xB0, 0xB0, 0xFF],
            false,
        );

        // Pre-render tall 5-column photographic masonry strip.
        let strip_size = [w, strip_h];
        let mut strip_bgra = vec![0u8; w as usize * strip_h as usize * 4];
        fill_rect(
            &mut strip_bgra,
            strip_size,
            0,
            0,
            w,
            strip_h,
            [0x14, 0x14, 0x14, 0xFF],
        );

        let feed_x0 = sidebar_w + 24;
        let feed_w = w.saturating_sub(feed_x0 + 24);
        let cols = 5u32;
        let gap = 22u32;
        let col_w = feed_w.saturating_sub(gap * (cols - 1)) / cols;
        let card_heights: [u32; 6] = [420, 560, 480, 620, 390, 520];
        let mut card_seed = 1u32;

        for col in 0..cols {
            let x0 = feed_x0 + col * (col_w + gap);
            let mut y = (col * 83) % 180;
            let mut idx = col as usize;
            while y + 360 < strip_h {
                let img_h = card_heights[idx % card_heights.len()];
                let caption_h = 92u32;
                if y + img_h + caption_h + 16 >= strip_h {
                    break;
                }
                draw_photo_card(
                    &mut strip_bgra,
                    strip_size,
                    x0,
                    y,
                    col_w,
                    img_h,
                    caption_h,
                    card_seed,
                );
                y += img_h + caption_h + 24;
                idx += 1;
                card_seed = card_seed.wrapping_add(1);
            }
        }

        Self {
            size,
            sidebar_w,
            header_h,
            strip_h,
            strip_bgra,
            chrome_bgra,
        }
    }

    /// Render frame at `scroll_y` offset into the 5-column photo strip while
    /// keeping the left navigation sidebar and top search header stationary.
    pub fn render(&self, scroll_y: u32) -> Vec<u8> {
        let [w, h] = self.size;
        let row_bytes = w as usize * 4;
        let mut out = self.chrome_bgra.clone();
        let feed_x_byte = (self.sidebar_w as usize) * 4;
        let strip_h = self.strip_h as usize;
        let base_scroll = (scroll_y as usize) % strip_h;
        for y in (self.header_h as usize)..(h as usize) {
            let src_y = (base_scroll + y) % strip_h;
            let dst_off = y * row_bytes + feed_x_byte;
            let src_off = src_y * row_bytes + feed_x_byte;
            let len = row_bytes - feed_x_byte;
            out[dst_off..dst_off + len].copy_from_slice(&self.strip_bgra[src_off..src_off + len]);
        }
        out
    }

    /// Render a stationary frame with a small blinking caret in the top search
    /// bar, modeling 10 FPS idle UI activity (~0.4–1.5 KB encoded P-frames)
    /// prior to a sudden 60 FPS scroll burst.
    pub fn render_idle_cursor(&self, scroll_y: u32, blink_on: bool) -> Vec<u8> {
        let mut out = self.render(scroll_y);
        let [w, _] = self.size;
        let search_w = w.saturating_sub(self.sidebar_w + 240).min(1200);
        let search_x = self.sidebar_w + (w.saturating_sub(self.sidebar_w + search_w)) / 2;
        let caret_color = if blink_on {
            [0xF2, 0xF2, 0xF2, 0xFF]
        } else {
            [0x26, 0x26, 0x26, 0xFF]
        };
        fill_rect(
            &mut out,
            self.size,
            search_x + 420.min(search_w.saturating_sub(24)),
            38,
            3,
            28,
            caret_color,
        );
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_photo_card(
    bgra: &mut [u8],
    size: [u32; 2],
    x0: u32,
    y0: u32,
    w: u32,
    img_h: u32,
    caption_h: u32,
    seed: u32,
) {
    let [sw, sh] = size;
    let x1 = x0.saturating_add(w).min(sw);
    let y1 = y0.saturating_add(img_h).min(sh);
    // Natural-image multi-frequency photographic palette per card.
    let palettes: [([u8; 3], [u8; 3], [u8; 3]); 6] = [
        ([38, 44, 52], [180, 175, 168], [220, 140, 80]),
        ([205, 198, 190], [65, 95, 130], [235, 190, 95]),
        ([185, 210, 232], [55, 72, 92], [230, 105, 120]),
        ([42, 65, 58], [215, 224, 212], [240, 200, 70]),
        ([228, 226, 222], [48, 45, 52], [80, 165, 235]),
        ([72, 54, 48], [230, 195, 172], [245, 115, 60]),
    ];
    let (c0, c1, accent) = palettes[(seed as usize) % palettes.len()];
    let cx = (w / 2) as i32 + ((seed as i32 * 37) % 80 - 40);
    let cy = (img_h / 2) as i32 + ((seed as i32 * 53) % 90 - 45);
    let radius_sq = ((w.min(img_h) / 3) as i32).pow(2).max(1);

    for y in y0..y1 {
        let ly = y - y0;
        let row_off = y as usize * sw as usize * 4;
        let fy = (ly * 255) / img_h.max(1);
        for x in x0..x1 {
            let lx = x - x0;
            let fx = (lx * 255) / w.max(1);
            // Smooth multi-scale lighting + deterministic mid-frequency photographic texture.
            let dx = lx as i32 - cx;
            let dy = ly as i32 - cy;
            let dist_sq = dx * dx + dy * dy;
            let in_subject = dist_sq < radius_sq;
            let ripple =
                ((((lx.wrapping_mul(3) + ly.wrapping_mul(5) + seed * 17) >> 3) & 31) as i32 - 16)
                    + ((((lx ^ (ly.wrapping_mul(2))) + seed * 11) & 15) as i32 - 8);
            let blend = ((fx * 2 + fy * 3) / 5).min(255) as i32;
            let mut ch = [0u8; 3];
            for i in 0..3 {
                let base = if in_subject {
                    let s = (i32::from(accent[i]) * (255 - blend / 3)
                        + i32::from(c1[i]) * (blend / 3))
                        / 255;
                    s + ripple
                } else {
                    let bg = (i32::from(c0[i]) * (255 - blend) + i32::from(c1[i]) * blend) / 255;
                    let stripe = if ((lx + ly / 2 + seed * 13) / 14).is_multiple_of(3) {
                        14
                    } else {
                        -8
                    };
                    bg + ripple / 2 + stripe
                };
                ch[i] = base.clamp(8, 248) as u8;
            }
            let idx = row_off + x as usize * 4;
            bgra[idx] = ch[0];
            bgra[idx + 1] = ch[1];
            bgra[idx + 2] = ch[2];
            bgra[idx + 3] = 0xFF;
        }
    }

    // Crisp poster headline overlay inside every second card (mirrors Xiaohongshu cover titles).
    if seed.is_multiple_of(2) {
        let banner_y = y0 + img_h * 58 / 100;
        fill_rect(
            bgra,
            size,
            x0 + 18,
            banner_y,
            w.saturating_sub(36),
            64,
            [0x1A, 0x1A, 0x1A, 0xFF],
        );
        draw_glyph_run(
            bgra,
            size,
            x0 + 28,
            banner_y + 12,
            w.saturating_sub(56),
            seed * 23 + 9,
            [0x40, 0xE2, 0xFF, 0xFF],
            false,
        );
        draw_glyph_run(
            bgra,
            size,
            x0 + 28,
            banner_y + 38,
            w.saturating_sub(56),
            seed * 29 + 3,
            [0xF2, 0xF2, 0xF2, 0xFF],
            false,
        );
    }

    // Caption area below photo (2 lines of high-contrast text + author row).
    let cap_y = y0 + img_h + 12;
    if cap_y + caption_h <= sh {
        draw_glyph_run(
            bgra,
            size,
            x0 + 8,
            cap_y,
            w.saturating_sub(16),
            seed * 31 + 5,
            [0xE6, 0xE6, 0xE6, 0xFF],
            false,
        );
        draw_glyph_run(
            bgra,
            size,
            x0 + 8,
            cap_y + 28,
            w.saturating_sub(64),
            seed * 37 + 11,
            [0xCC, 0xCC, 0xCC, 0xFF],
            false,
        );
        // Author avatar + name.
        fill_rect(
            bgra,
            size,
            x0 + 8,
            cap_y + 58,
            22,
            22,
            [accent[0], accent[1], accent[2], 0xFF],
        );
        draw_glyph_run(
            bgra,
            size,
            x0 + 38,
            cap_y + 60,
            w.saturating_sub(96),
            seed * 41 + 1,
            [0x92, 0x92, 0x92, 0xFF],
            false,
        );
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
