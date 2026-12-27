//! Native app artwork, crisp Lanczos3 resizing, and per-Remote procedural or
//! custom icon rendering. Only presented remote windows carry a Remote badge.
use crate::profiles::RemoteAppearance;
use image::{Rgba, RgbaImage, imageops};
use std::{
    collections::HashMap,
    path::Path,
    sync::{OnceLock, RwLock},
};
use tauri::image::Image;

static REMOTE_APPEARANCES: OnceLock<RwLock<HashMap<String, RemoteAppearance>>> = OnceLock::new();

fn appearances() -> &'static RwLock<HashMap<String, RemoteAppearance>> {
    REMOTE_APPEARANCES.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn set_remote_appearance(backend_id: &str, appearance: RemoteAppearance) {
    if let Ok(mut map) = appearances().write() {
        map.insert(backend_id.to_owned(), appearance);
    }
}

pub(crate) fn remove_remote_appearance(backend_id: &str) {
    if let Ok(mut map) = appearances().write() {
        map.remove(backend_id);
    }
}

pub(crate) fn remote_appearance(backend_id: &str) -> RemoteAppearance {
    appearances()
        .read()
        .ok()
        .and_then(|map| map.get(backend_id).cloned())
        .unwrap_or_default()
}

pub fn fallback() -> tauri::image::Image<'static> {
    tauri::include_image!("icons/remote-window.png")
}

pub fn brand() -> tauri::image::Image<'static> {
    tauri::include_image!("icons/128x128.png")
}

/// Premultiplied-alpha Lanczos3 resize so transparent icon borders never bleed
/// dark or colored fringes when downscaling to exact Windows DPI icon sizes.
pub fn resize_lanczos3(source: &Image<'_>, target_w: u32, target_h: u32) -> Option<Image<'static>> {
    let (sw, sh) = (source.width(), source.height());
    if !(1..=1024).contains(&sw)
        || !(1..=1024).contains(&sh)
        || !(1..=1024).contains(&target_w)
        || !(1..=1024).contains(&target_h)
        || source.rgba().len() != (sw * sh * 4) as usize
    {
        return None;
    }
    if sw == target_w && sh == target_h {
        return Some(Image::new_owned(source.rgba().to_vec(), sw, sh));
    }
    let mut premul = Vec::with_capacity(source.rgba().len());
    for &[r, g, b, a] in source.rgba().as_chunks::<4>().0 {
        let af = f32::from(a) / 255.0;
        premul.push((f32::from(r) * af).round().clamp(0.0, 255.0) as u8);
        premul.push((f32::from(g) * af).round().clamp(0.0, 255.0) as u8);
        premul.push((f32::from(b) * af).round().clamp(0.0, 255.0) as u8);
        premul.push(a);
    }
    let src_img = RgbaImage::from_raw(sw, sh, premul)?;
    let resized = imageops::resize(&src_img, target_w, target_h, imageops::FilterType::Lanczos3);
    let mut straight = resized.into_raw();
    for px in straight.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let af = f32::from(a) / 255.0;
            px[0] = (f32::from(px[0]) / af).round().clamp(0.0, 255.0) as u8;
            px[1] = (f32::from(px[1]) / af).round().clamp(0.0, 255.0) as u8;
            px[2] = (f32::from(px[2]) / af).round().clamp(0.0, 255.0) as u8;
        }
    }
    Some(Image::new_owned(straight, target_w, target_h))
}

/// Resize preserving aspect ratio and centering into a square `edge x edge`
/// transparent canvas using premultiplied-alpha Lanczos3.
fn fit_square_lanczos3(source: &Image<'_>, edge: u32) -> Option<Image<'static>> {
    let (sw, sh) = (source.width(), source.height());
    if !(1..=1024).contains(&sw)
        || !(1..=1024).contains(&sh)
        || !(1..=1024).contains(&edge)
        || source.rgba().len() != (sw * sh * 4) as usize
    {
        return None;
    }
    if sw == edge && sh == edge {
        return Some(Image::new_owned(source.rgba().to_vec(), edge, edge));
    }
    let max_dim = sw.max(sh);
    let dst_w = ((u64::from(sw) * u64::from(edge) + u64::from(max_dim / 2)) / u64::from(max_dim))
        .clamp(1, u64::from(edge)) as u32;
    let dst_h = ((u64::from(sh) * u64::from(edge) + u64::from(max_dim / 2)) / u64::from(max_dim))
        .clamp(1, u64::from(edge)) as u32;
    let scaled = resize_lanczos3(source, dst_w, dst_h)?;
    if dst_w == edge && dst_h == edge {
        return Some(scaled);
    }
    let mut canvas = vec![0u8; (edge * edge * 4) as usize];
    let ox = ((edge - dst_w) / 2) as usize;
    let oy = ((edge - dst_h) / 2) as usize;
    for y in 0..dst_h as usize {
        let src_start = y * dst_w as usize * 4;
        let dst_start = ((oy + y) * edge as usize + ox) * 4;
        canvas[dst_start..dst_start + dst_w as usize * 4]
            .copy_from_slice(&scaled.rgba()[src_start..src_start + dst_w as usize * 4]);
    }
    Some(Image::new_owned(canvas, edge, edge))
}

fn load_custom_icon_image(path: &Path) -> Option<Image<'static>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let decoded = image::open(path).ok()?.into_rgba8();
    let (w, h) = decoded.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    if w <= 1024 && h <= 1024 {
        return Some(Image::new_owned(decoded.into_raw(), w, h));
    }
    let max_dim = w.max(h);
    let nw = ((u64::from(w) * 256) / u64::from(max_dim)).clamp(1, 256) as u32;
    let nh = ((u64::from(h) * 256) / u64::from(max_dim)).clamp(1, 256) as u32;
    let shrunk = imageops::resize(&decoded, nw, nh, imageops::FilterType::Lanczos3);
    Some(Image::new_owned(shrunk.into_raw(), nw, nh))
}

/// Encodes a user-selected custom icon image as a compact 64x64 PNG data URL
/// for immediate display inside the React launcher UI.
#[cfg(windows)]
pub(crate) fn custom_icon_data_url(path: &Path) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let source = load_custom_icon_image(path)?;
    let fitted = fit_square_lanczos3(&source, 64)?;
    let mut encoded = Vec::new();
    let mut encoder = png::Encoder::new(&mut encoded, fitted.width(), fitted.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(fitted.rgba()).ok()?;
    writer.finish().ok()?;
    Some(format!("data:image/png;base64,{}", STANDARD.encode(encoded)))
}

#[cfg(not(windows))]
pub(crate) fn custom_icon_data_url(_path: &Path) -> Option<String> {
    None
}

/// Renders a crisp, anti-aliased Remote icon for taskbar anchors and desktop
/// views. If the user configured a custom PNG/ICO/JPG/WebP image, it is fitted
/// cleanly at the requested edge; otherwise renders the colored rounded tile
/// with the chosen geometric glyph.
pub(crate) fn render_remote_mark(appearance: &RemoteAppearance, edge: u32) -> Image<'static> {
    let edge = edge.clamp(8, 256);
    if let Some(path) = appearance.custom_icon_path.as_deref()
        && let Some(custom) = load_custom_icon_image(path)
        && let Some(fitted) = fit_square_lanczos3(&custom, edge)
    {
        return fitted;
    }
    render_procedural_tile(appearance.color_rgb(), &appearance.icon, edge, false)
}

/// Renders a compact, high-contrast corner badge stamped onto mapped windows of
/// a Remote. Adds a subtle outer contrast rim so the badge remains legible over
/// any light, dark, or colorful application icon.
pub(crate) fn render_remote_badge(appearance: &RemoteAppearance, edge: u32) -> Image<'static> {
    let edge = edge.clamp(6, 128);
    if let Some(path) = appearance.custom_icon_path.as_deref()
        && let Some(custom) = load_custom_icon_image(path)
    {
        return render_custom_badge(&custom, appearance.color_rgb(), edge);
    }
    render_procedural_tile(appearance.color_rgb(), &appearance.icon, edge, true)
}

fn render_custom_badge(source: &Image<'_>, rgb: [u8; 3], edge: u32) -> Image<'static> {
    let mut canvas = render_rounded_tile_backdrop(rgb, edge, true);
    let inset = (edge / 7).max(2);
    let inner_edge = edge.saturating_sub(inset * 2).max(4);
    if let Some(fitted) = fit_square_lanczos3(source, inner_edge)
        && let Some(overlay) = RgbaImage::from_raw(inner_edge, inner_edge, fitted.rgba().to_vec())
    {
        imageops::overlay(&mut canvas, &overlay, i64::from(inset), i64::from(inset));
    }
    Image::new_owned(canvas.into_raw(), edge, edge)
}

fn render_rounded_tile_backdrop(rgb: [u8; 3], edge: u32, with_contrast_rim: bool) -> RgbaImage {
    let mut img = RgbaImage::new(edge, edge);
    let size = edge as f32;
    let margin = if with_contrast_rim {
        0.0
    } else {
        (size * 0.04).round()
    };
    let half = size * 0.5 - margin;
    let radius = if with_contrast_rim {
        (size * 0.25).clamp(2.0, 6.0)
    } else {
        (half * 0.48).max(2.0)
    };
    let border_w = if with_contrast_rim { 1.0f32 } else { 0.0 };

    for y in 0..edge {
        for x in 0..edge {
            let px = x as f32 + 0.5 - size * 0.5;
            let py = y as f32 + 0.5 - size * 0.5;
            let d = sd_rounded_box(px, py, half, half, radius);
            let outer_cov = smoothstep(0.45, -0.45, d);
            if outer_cov <= 0.001 {
                continue;
            }
            let t = (y as f32 / size.max(1.0)).clamp(0.0, 1.0);
            let shade = if with_contrast_rim {
                1.04 - 0.08 * t
            } else {
                1.08 - 0.16 * t
            };
            let mut r = (f32::from(rgb[0]) * shade).clamp(0.0, 255.0);
            let mut g = (f32::from(rgb[1]) * shade).clamp(0.0, 255.0);
            let mut b = (f32::from(rgb[2]) * shade).clamp(0.0, 255.0);

            if with_contrast_rim {
                // Crisp 1px dark outer rim keeps the badge sharply separated
                // over light, dark, or vivid app icons without eating the interior.
                let rim_t = smoothstep(-border_w - 0.35, -border_w + 0.35, d);
                let rim_c = 16.0f32;
                r = r * (1.0 - rim_t * 0.72) + rim_c * (rim_t * 0.72);
                g = g * (1.0 - rim_t * 0.72) + rim_c * (rim_t * 0.72);
                b = b * (1.0 - rim_t * 0.72) + rim_c * (rim_t * 0.72);
            } else {
                // Delicate top-edge inner highlight on full-size taskbar tiles.
                let hi_t = smoothstep(-1.6, -0.35, d) * (1.0 - t).powf(2.0) * 0.22;
                r = r + (255.0 - r) * hi_t;
                g = g + (255.0 - g) * hi_t;
                b = b + (255.0 - b) * hi_t;
            }
            img.put_pixel(
                x,
                y,
                Rgba([
                    r.round() as u8,
                    g.round() as u8,
                    b.round() as u8,
                    (outer_cov * 255.0).round() as u8,
                ]),
            );
        }
    }
    img
}

/// 4x4 supersampled SDF renderer with pixel-aligned optical sizing for small
/// corner badges so both full-size taskbar icons and 16-24px badges render
/// razor-sharp without SDF halo blur. Shares exact 24x24 design geometry with
/// `apps/desktop/src/ui/remote-mark.tsx` (`RemoteGlyph`).
fn render_procedural_tile(
    rgb: [u8; 3],
    icon_key: &str,
    edge: u32,
    with_contrast_rim: bool,
) -> Image<'static> {
    let mut canvas = render_rounded_tile_backdrop(rgb, edge, with_contrast_rim);
    let size = edge as f32;
    let margin = if with_contrast_rim { 1.0 } else { size * 0.04 };
    let tile_span = (size - 2.0 * margin).max(4.0);
    let glyph_span = tile_span * if with_contrast_rim { 0.74 } else { 0.62 };
    let ink = if is_light_rgb(rgb) { 20.0f32 } else { 255.0f32 };
    let badge_optical = with_contrast_rim && edge <= 28;

    // 4x4 subpixel grid (samples at 0.125..0.875) provides 16-level AA on
    // curves/diagonals; keeping aa_px < 0.125 guarantees exact integer-aligned
    // horizontal/vertical edges hit 100% opaque ink with zero halo bleed.
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let aa_px = if badge_optical { 0.08 } else { 0.12 };
    let aa_svg = (aa_px * 24.0 / glyph_span.max(6.0)).clamp(0.08, 0.65);
    let stroke_r = if badge_optical {
        // Ensure strokes are at least ~1.4 physical pixels on small badges so
        // horizontal/vertical bars hit full opaque white without grey wash.
        (0.75 * 24.0 / glyph_span.max(6.0)).clamp(1.15, 1.85)
    } else {
        1.05
    };

    for y in 0..edge {
        for x in 0..edge {
            let dst = canvas.get_pixel(x, y).0;
            if dst[3] == 0 {
                continue;
            }
            let mut glyph_cov = 0.0f32;
            for &oy in &SUB {
                let py = y as f32 + oy;
                let sy = 12.0 + ((py - size * 0.5) / glyph_span) * 24.0;
                for &ox in &SUB {
                    let px = x as f32 + ox;
                    let sx = 12.0 + ((px - size * 0.5) / glyph_span) * 24.0;
                    let d = if badge_optical {
                        badge_glyph_sdf(icon_key, px, py, size)
                    } else {
                        glyph_sdf(icon_key, sx, sy, stroke_r)
                    };
                    let aa = if badge_optical { aa_px } else { aa_svg };
                    glyph_cov += smoothstep(aa, -aa, d);
                }
            }
            glyph_cov *= 1.0 / 16.0;
            if glyph_cov <= 0.002 {
                continue;
            }
            let r = (f32::from(dst[0]) * (1.0 - glyph_cov) + ink * glyph_cov).round() as u8;
            let g = (f32::from(dst[1]) * (1.0 - glyph_cov) + ink * glyph_cov).round() as u8;
            let b = (f32::from(dst[2]) * (1.0 - glyph_cov) + ink * glyph_cov).round() as u8;
            canvas.put_pixel(x, y, Rgba([r, g, b, dst[3]]));
        }
    }
    Image::new_owned(canvas.into_raw(), edge, edge)
}

/// Pixel-aligned SDF in physical badge pixel coordinates (`0..size`) for tiny
/// `<= 28px` corner badges. Snapping horizontal/vertical bars symmetrically
/// onto exact integer pixel boundaries for both even and odd badge sizes
/// produces crisp 100%-opaque strokes with clean interior cutouts.
fn badge_glyph_sdf(icon_key: &str, px: f32, py: f32, size: f32) -> f32 {
    let cx = size * 0.5;
    let cy = size * 0.5;
    let u = size / 20.0; // 1.0 at the native 20px badge on 200% DPI (48px taskbar icon)
    // Snap stroke thickness to whole physical pixels (2px = 1dp at 200% DPI,
    // 1px at 100%-150% DPI) so both outer and inner bar edges align to pixels.
    let stroke = if size >= 17.0 {
        (2.0 * u).round().max(2.0)
    } else {
        1.0
    };

    match icon_key {
        "desktop" => {
            // Symmetric integer-aligned monitor frame, visible centered stem,
            // and clean horizontal base foot (12x12 centered inside 20x20).
            let x0 = (cx - 6.0 * u).round();
            let x1 = size - x0;
            let y0 = (cy - 6.0 * u).round();
            let y1 = (cy + 2.0 * u).round().max(y0 + stroke * 2.0 + 2.0);
            let outer = rect_sdf(px, py, x0, y0, x1, y1, (1.5 * u).max(1.0));
            let inner = rect_sdf(
                px,
                py,
                x0 + stroke,
                y0 + stroke,
                x1 - stroke,
                y1 - stroke,
                0.25,
            );
            let frame = outer.max(-inner);

            let base_y1 = size - y0;
            let base_y0 = (base_y1 - stroke).max(y1 + 1.0);
            let stem_x0 = (cx - stroke * 0.5).round();
            let stem_x1 = size - stem_x0;
            let stem = rect_sdf(px, py, stem_x0, y1 - 0.5, stem_x1, base_y0 + 0.5, 0.0);
            let base_x0 = (cx - 3.0 * u).round();
            let base_x1 = size - base_x0;
            let base = rect_sdf(
                px,
                py,
                base_x0,
                base_y0,
                base_x1,
                base_y1,
                (0.75 * u).min(stroke * 0.45),
            );
            frame.min(stem).min(base)
        }
        "laptop" => {
            let x0 = (cx - 5.0 * u).round();
            let x1 = size - x0;
            let y0 = (cy - 6.0 * u).round();
            let y1 = (cy + 2.0 * u).round().max(y0 + stroke * 2.0 + 2.0);
            let outer = rect_sdf(px, py, x0, y0, x1, y1, (1.4 * u).max(1.0));
            let inner = rect_sdf(
                px,
                py,
                x0 + stroke,
                y0 + stroke,
                x1 - stroke,
                y1 - stroke,
                0.25,
            );
            let screen = outer.max(-inner);

            let gap = (1.0 * u).round().max(1.0);
            let deck_y0 = y1 + gap;
            let deck_y1 = (deck_y0 + stroke).min(size - 2.0);
            let deck_x0 = (cx - 7.0 * u).round().max(2.0);
            let deck_x1 = size - deck_x0;
            let deck = rect_sdf(
                px,
                py,
                deck_x0,
                deck_y0,
                deck_x1,
                deck_y1,
                (0.75 * u).min((deck_y1 - deck_y0) * 0.45),
            );
            screen.min(deck)
        }
        "server" => {
            // Two crisp pixel-aligned rack bars with a symmetric gap and clean LED cutouts.
            let x0 = (cx - 6.0 * u).round();
            let x1 = size - x0;
            let y0 = (cy - 6.0 * u).round();
            let y3 = size - y0;
            let top_y1 = (cy - 1.0 * u).round().max(y0 + 2.0);
            let bot_y0 = size - top_y1;
            let r = (1.25 * u).clamp(0.75, (top_y1 - y0) * 0.4);
            let led_x = x0 + (2.5 * u).max(1.8);
            let led_r = (0.95 * u).max(0.65);
            let top_cy = (y0 + top_y1) * 0.5;
            let bot_cy = (bot_y0 + y3) * 0.5;
            let top = rect_sdf(px, py, x0, y0, x1, top_y1, r)
                .max(-sd_circle(px - led_x, py - top_cy, led_r));
            let bot = rect_sdf(px, py, x0, bot_y0, x1, y3, r)
                .max(-sd_circle(px - led_x, py - bot_cy, led_r));
            top.min(bot)
        }
        "terminal" => {
            let sr = (stroke * 0.5).max(0.65);
            let left_x = (cx - 5.5 * u).round() + 0.5;
            let tip_x = (cx - 0.5 * u).round() - 0.5;
            let top_y = (cy - 4.0 * u).round();
            let bot_y = size - top_y;
            let upper = sd_segment(px, py, left_x, top_y, tip_x, cy) - sr;
            let lower = sd_segment(px, py, tip_x, cy, left_x, bot_y) - sr;
            let ul_y1 = (cy + 5.0 * u).round();
            let ul_y0 = ul_y1 - stroke;
            let ul_x0 = (cx + 1.0 * u).round();
            let ul_x1 = (cx + 6.0 * u).round();
            let underscore = rect_sdf(
                px,
                py,
                ul_x0,
                ul_y0,
                ul_x1,
                ul_y1,
                (0.65 * u).min(stroke * 0.45),
            );
            upper.min(lower).min(underscore)
        }
        "spark" => {
            let r = (6.5 * u).max(3.5);
            let ax = (px - cx).abs();
            let ay = (py - cy).abs();
            sd_box(ax, ay, r, r).max(r - (ax - r).hypot(ay - r))
        }
        _ => {
            // "grid": four symmetric integer-snapped rounded squares separated by a crisp cross.
            let x0 = (cx - 6.0 * u).round();
            let x1 = size - x0;
            let mid0 = (cx - 1.0 * u).round().max(x0 + 2.0);
            let mid1 = size - mid0;
            let r = (1.15 * u).clamp(0.5, (mid0 - x0) * 0.35);
            let tl = rect_sdf(px, py, x0, x0, mid0, mid0, r);
            let tr = rect_sdf(px, py, mid1, x0, x1, mid0, r);
            let bl = rect_sdf(px, py, x0, mid1, mid0, x1, r);
            let br = rect_sdf(px, py, mid1, mid1, x1, x1, r);
            tl.min(tr).min(bl).min(br)
        }
    }
}

fn rect_sdf(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.1);
    let hy = ((y1 - y0) * 0.5).max(0.1);
    sd_rounded_box(px - cx, py - cy, hx, hy, r)
}

fn is_light_rgb(rgb: [u8; 3]) -> bool {
    0.299 * f32::from(rgb[0]) + 0.587 * f32::from(rgb[1]) + 0.114 * f32::from(rgb[2]) > 186.0
}

fn glyph_sdf(icon_key: &str, sx: f32, sy: f32, stroke_r: f32) -> f32 {
    match icon_key {
        "desktop" => {
            let frame = sd_rounded_box(sx - 12.0, sy - 10.0, 9.0, 6.0, 2.0).abs() - stroke_r;
            let stem = sd_segment(sx, sy, 12.0, 16.0, 12.0, 20.0) - stroke_r;
            let base = sd_segment(sx, sy, 8.0, 20.0, 16.0, 20.0) - stroke_r;
            frame.min(stem).min(base)
        }
        "laptop" => {
            let screen = sd_rounded_box(sx - 12.0, sy - 10.25, 7.5, 5.25, 1.8).abs() - stroke_r;
            let deck = sd_segment(sx, sy, 2.5, 19.0, 21.5, 19.0) - stroke_r;
            screen.min(deck)
        }
        "server" => {
            let top = sd_rounded_box(sx - 12.0, sy - 7.25, 8.5, 3.25, 1.8).abs() - stroke_r;
            let bot = sd_rounded_box(sx - 12.0, sy - 16.75, 8.5, 3.25, 1.8).abs() - stroke_r;
            let top_led = sd_circle(sx - 7.25, sy - 7.25, 1.15);
            let bot_led = sd_circle(sx - 7.25, sy - 16.75, 1.15);
            top.min(bot).min(top_led).min(bot_led)
        }
        "terminal" => {
            let upper = sd_segment(sx, sy, 4.5, 7.0, 10.0, 12.0) - stroke_r;
            let lower = sd_segment(sx, sy, 10.0, 12.0, 4.5, 17.0) - stroke_r;
            let underscore = sd_segment(sx, sy, 12.5, 17.0, 19.5, 17.0) - stroke_r;
            upper.min(lower).min(underscore)
        }
        "spark" => {
            // Exact 4-arc concave 4-point star matching `RemoteGlyph` SVG path.
            let ax = (sx - 12.0).abs();
            let ay = (sy - 12.0).abs();
            sd_box(ax, ay, 8.5, 8.5).max(8.5 - (ax - 8.5).hypot(ay - 8.5))
        }
        _ => {
            // "grid": four equal rounded squares in a 2x2 grid with clean 3-unit gap.
            let tl = sd_rounded_box(sx - 7.0, sy - 7.0, 3.5, 3.5, 1.8);
            let tr = sd_rounded_box(sx - 17.0, sy - 7.0, 3.5, 3.5, 1.8);
            let bl = sd_rounded_box(sx - 7.0, sy - 17.0, 3.5, 3.5, 1.8);
            let br = sd_rounded_box(sx - 17.0, sy - 17.0, 3.5, 3.5, 1.8);
            tl.min(tr).min(bl).min(br)
        }
    }
}

fn sd_box(px: f32, py: f32, bx: f32, by: f32) -> f32 {
    let qx = px.abs() - bx;
    let qy = py.abs() - by;
    (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0)
}

fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let r = r.min(bx).min(by);
    sd_box(px, py, bx - r, by - r) - r
}

fn sd_circle(px: f32, py: f32, r: f32) -> f32 {
    px.hypot(py) - r
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Composite the Remote's badge at exact DPI target size (`target_edge x target_edge`),
/// gently insetting the source app icon (~92%, i.e. ~2pt on a 24pt taskbar icon)
/// anchored to the left and slightly above vertical center (`y = margin / 3`) so
/// the app stays optically full-sized next to native icons while the Remote
/// corner badge hangs naturally off the bottom-right edge.
pub(crate) fn mapped_for_remote(
    source: &Image<'_>,
    appearance: &RemoteAppearance,
    target_edge: u32,
) -> Option<Image<'static>> {
    if !(1..=1024).contains(&target_edge) {
        return None;
    }
    let app_edge =
        ((u64::from(target_edge) * 11 + 6) / 12).clamp(1, u64::from(target_edge)) as u32;
    let margin = target_edge.saturating_sub(app_edge);
    let app_y = i64::from(margin / 3);
    let fitted = fit_square_lanczos3(source, app_edge)?;
    let app_img = RgbaImage::from_raw(app_edge, app_edge, fitted.rgba().to_vec())?;
    let mut canvas = RgbaImage::new(target_edge, target_edge);
    imageops::overlay(&mut canvas, &app_img, 0, app_y);

    let badge_edge = (target_edge * 13).div_ceil(32).clamp(6, target_edge);
    let badge = render_remote_badge(appearance, badge_edge);
    let badge_img = RgbaImage::from_raw(badge.width(), badge.height(), badge.rgba().to_vec())?;
    imageops::overlay(
        &mut canvas,
        &badge_img,
        i64::from(target_edge - badge_edge),
        i64::from(target_edge - badge_edge),
    );
    Some(Image::new_owned(canvas.into_raw(), target_edge, target_edge))
}

/// Composite onto an owned copy preserving source dimensions. Launcher results
/// and previews share the original remote artwork, including its alpha channel.
pub fn mapped(source: &Image<'_>) -> Option<Image<'static>> {
    let (w, h) = (source.width(), source.height());
    if !(1..=1024).contains(&w)
        || !(1..=1024).contains(&h)
        || source.rgba().len() != (w * h * 4) as usize
    {
        return None;
    }
    let mut canvas = RgbaImage::from_raw(w, h, source.rgba().to_vec())?;
    let edge = (w.min(h) * 7).div_ceil(16);
    let badge = render_remote_badge(&RemoteAppearance::default(), edge);
    let badge_img = RgbaImage::from_raw(badge.width(), badge.height(), badge.rgba().to_vec())?;
    imageops::overlay(&mut canvas, &badge_img, (w - edge).into(), (h - edge).into());
    Some(Image::new_owned(canvas.into_raw(), w, h))
}

pub fn mapped_application(id: &str) -> Image<'static> {
    mapped(&application(id)).expect("embedded application icon has valid RGBA pixels")
}

pub fn application(id: &str) -> tauri::image::Image<'static> {
    match id {
        "code" => tauri::include_image!("../public/app-icons/code.png"),
        "edge" => tauri::include_image!("../public/app-icons/edge.png"),
        "music" => tauri::include_image!("../public/app-icons/music.png"),
        "terminal" => tauri::include_image!("../public/app-icons/terminal.png"),
        "files" => tauri::include_image!("../public/app-icons/files.png"),
        "design" => tauri::include_image!("../public/app-icons/design.png"),
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_badge_preserves_pixels_outside_its_corner_and_updates_with_the_source() {
        for (w, h) in [(16, 16), (24, 24), (32, 32), (48, 48), (64, 40), (256, 256)] {
            let edge = (w.min(h) * 7u32).div_ceil(16);
            for base in [[238, 120, 4, 255], [111, 99, 77, 0]] {
                let rgba = base.repeat((w * h) as usize);
                let source = Image::new(&rgba, w, h);
                let result = mapped(&source).unwrap();
                for y in 0..h {
                    for x in 0..w {
                        let i = ((y * w + x) * 4) as usize;
                        if x < w - edge || y < h - edge {
                            assert_eq!(result.rgba()[i..i + 4], base);
                        }
                    }
                }
                let center = (((h - edge / 2) * w + w - edge / 2) * 4) as usize;
                assert_ne!(result.rgba()[center..center + 4], base);
                assert_eq!(result.rgba()[center + 3], 255);
            }
        }
        assert!(mapped(&Image::new(&[], 2, 2)).is_none());
    }

    #[test]
    fn per_remote_mark_and_badge_reflect_color_and_icon_choices() {
        let emerald = RemoteAppearance {
            color: "emerald".into(),
            icon: "terminal".into(),
            custom_icon_path: None,
        };
        let rose = RemoteAppearance {
            color: "rose".into(),
            icon: "spark".into(),
            custom_icon_path: None,
        };
        let mark_a = render_remote_mark(&emerald, 64);
        let mark_b = render_remote_mark(&rose, 64);
        assert_eq!((mark_a.width(), mark_a.height()), (64, 64));
        assert_ne!(mark_a.rgba(), mark_b.rgba());

        let base = [240, 240, 240, 255].repeat(128 * 128);
        let src = Image::new(&base, 128, 128);
        let badged_a = mapped_for_remote(&src, &emerald, 64).unwrap();
        let badged_b = mapped_for_remote(&src, &rose, 64).unwrap();
        assert_eq!((badged_a.width(), badged_a.height()), (64, 64));
        assert_ne!(badged_a.rgba(), badged_b.rgba());
        // Source app icon is gently inset (~92%) on the left, slightly above
        // vertical center (y = margin / 3 = 1px at 64px) so the bottom-right
        // badge hangs naturally while the app stays optically full-sized.
        let top_edge_alpha = badged_a.rgba()[3];
        let app_top_left_alpha = badged_a.rgba()[(64 * 4) + 3];
        let top_right_alpha = badged_a.rgba()[(63 * 4) + 3];
        let bottom_left_alpha = badged_a.rgba()[(63 * 64 * 4) + 3];
        assert_eq!(top_edge_alpha, 0);
        assert_eq!(app_top_left_alpha, 255);
        assert_eq!(top_right_alpha, 0);
        assert_eq!(bottom_left_alpha, 0);
    }

    #[test]
    fn small_corner_badges_render_crisp_full_contrast_glyphs() {
        let keys = ["desktop", "laptop", "server", "terminal", "spark", "grid"];
        for icon in keys {
            let appearance = RemoteAppearance {
                color: "blue".into(),
                icon: icon.into(),
                custom_icon_path: None,
            };
            let badge = render_remote_badge(&appearance, 20);
            let white_pixels = badge
                .rgba()
                .chunks_exact(4)
                .filter(|px| px[3] == 255 && px[0] >= 250 && px[1] >= 250 && px[2] >= 250)
                .count();
            assert!(
                white_pixels >= 16,
                "badge icon {icon} at 20px should have crisp full-white strokes, got {white_pixels}"
            );
        }
    }
}
