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
    let margin = if with_contrast_rim { 0.75 } else { size * 0.04 };
    let half = size * 0.5 - margin;
    let radius = (half * 0.48).max(2.0);
    let border_w = if with_contrast_rim {
        (size * 0.08).clamp(1.0, 2.5)
    } else {
        0.0
    };

    for y in 0..edge {
        for x in 0..edge {
            let px = x as f32 + 0.5 - size * 0.5;
            let py = y as f32 + 0.5 - size * 0.5;
            let d = sd_rounded_box(px, py, half, half, radius);
            let outer_cov = smoothstep(0.6, -0.6, d);
            if outer_cov <= 0.001 {
                continue;
            }
            let t = (y as f32 / size.max(1.0)).clamp(0.0, 1.0);
            // Subtle top-to-bottom lighting gradient for crisp visual depth.
            let shade = 1.08 - 0.16 * t;
            let mut r = (f32::from(rgb[0]) * shade).clamp(0.0, 255.0);
            let mut g = (f32::from(rgb[1]) * shade).clamp(0.0, 255.0);
            let mut b = (f32::from(rgb[2]) * shade).clamp(0.0, 255.0);

            if with_contrast_rim {
                let rim_t = smoothstep(-border_w - 0.5, -border_w + 0.5, d);
                // Crisp dark-neutral rim around the colored badge keeps edges
                // sharp over white, dark, or saturated app icons alike.
                let rim_c = 18.0f32;
                r = r * (1.0 - rim_t * 0.75) + rim_c * (rim_t * 0.75);
                g = g * (1.0 - rim_t * 0.75) + rim_c * (rim_t * 0.75);
                b = b * (1.0 - rim_t * 0.75) + rim_c * (rim_t * 0.75);
            } else {
                // Delicate top-edge inner highlight on full-size taskbar tiles.
                let hi_t = smoothstep(-1.8, -0.4, d) * (1.0 - t).powf(2.0) * 0.24;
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

/// 2x2 supersampled SDF renderer for crisp geometric icons at any pixel edge.
fn render_procedural_tile(
    rgb: [u8; 3],
    icon_key: &str,
    edge: u32,
    with_contrast_rim: bool,
) -> Image<'static> {
    let mut canvas = render_rounded_tile_backdrop(rgb, edge, with_contrast_rim);
    let size = edge as f32;
    let scale = if with_contrast_rim { 0.84 } else { 0.92 };

    // 2x2 subpixel grid gives smooth anti-aliasing even at 14px corner badges.
    const SUB: [(f32, f32); 4] = [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)];
    let aa_px = 1.15 / (size * scale).max(6.0);

    for y in 0..edge {
        for x in 0..edge {
            let dst = canvas.get_pixel(x, y).0;
            if dst[3] == 0 {
                continue;
            }
            let mut glyph_cov = 0.0f32;
            for &(ox, oy) in &SUB {
                let nx = ((x as f32 + ox) / size * 2.0 - 1.0) / scale;
                let ny = ((y as f32 + oy) / size * 2.0 - 1.0) / scale;
                let d = glyph_sdf(icon_key, nx, ny);
                glyph_cov += smoothstep(aa_px, -aa_px, d);
            }
            glyph_cov *= 0.25;
            if glyph_cov <= 0.002 {
                continue;
            }
            // Pure crisp white symbol over the colored tile.
            let alpha = glyph_cov * 0.96;
            let r = (f32::from(dst[0]) * (1.0 - alpha) + 255.0 * alpha).round() as u8;
            let g = (f32::from(dst[1]) * (1.0 - alpha) + 255.0 * alpha).round() as u8;
            let b = (f32::from(dst[2]) * (1.0 - alpha) + 255.0 * alpha).round() as u8;
            canvas.put_pixel(x, y, Rgba([r, g, b, dst[3]]));
        }
    }
    Image::new_owned(canvas.into_raw(), edge, edge)
}

fn glyph_sdf(icon_key: &str, x: f32, y: f32) -> f32 {
    match icon_key {
        "desktop" => {
            // Monitor bezel (hollow rounded rect) + stand stem + base.
            let outer = sd_rounded_box(x, y + 0.11, 0.56, 0.39, 0.08);
            let inner = sd_rounded_box(x, y + 0.11, 0.41, 0.24, 0.03);
            let frame = outer.max(-inner);
            let stem = sd_box(x, y - 0.37, 0.085, 0.11);
            let base = sd_rounded_box(x, y - 0.49, 0.28, 0.06, 0.04);
            frame.min(stem).min(base)
        }
        "laptop" => {
            let outer = sd_rounded_box(x, y + 0.10, 0.49, 0.34, 0.07);
            let inner = sd_rounded_box(x, y + 0.10, 0.35, 0.20, 0.03);
            let screen = outer.max(-inner);
            let deck = sd_rounded_box(x, y - 0.35, 0.62, 0.07, 0.04);
            screen.min(deck)
        }
        "server" => {
            // Two stacked rack units with LED cutouts on the right.
            let top = sd_rounded_box(x, y + 0.24, 0.54, 0.18, 0.07);
            let top_led = sd_circle(x - 0.31, y + 0.24, 0.065);
            let bot = sd_rounded_box(x, y - 0.24, 0.54, 0.18, 0.07);
            let bot_led = sd_circle(x - 0.31, y - 0.24, 0.065);
            top.max(-top_led).min(bot.max(-bot_led))
        }
        "terminal" => {
            // Bold ">_" shell prompt.
            let upper = sd_segment(x, y, -0.44, -0.26, -0.10, 0.0) - 0.085;
            let lower = sd_segment(x, y, -0.10, 0.0, -0.44, 0.26) - 0.085;
            let underscore = sd_rounded_box(x - 0.24, y - 0.25, 0.24, 0.075, 0.04);
            upper.min(lower).min(underscore)
        }
        "spark" => {
            // 4-point star / diamond glyph.
            let ax = x.abs();
            let ay = y.abs();
            // Smooth concave diamond: |x|^0.65 + |y|^0.65 <= r^0.65
            let p = 0.65f32;
            let v = ax.powf(p) + ay.powf(p);
            (v.powf(1.0 / p) - 0.58) * 0.72
        }
        _ => {
            // "grid": AnyRemote's signature 2x2 window panes mark.
            let top_bar = sd_rounded_box(x, y + 0.36, 0.52, 0.13, 0.06);
            let left_pane = sd_rounded_box(x + 0.26, y - 0.16, 0.26, 0.30, 0.07);
            let right_pane = sd_rounded_box(x - 0.26, y - 0.16, 0.26, 0.30, 0.07);
            top_bar.min(left_pane).min(right_pane)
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
/// using premultiplied-alpha Lanczos3 for the source app icon and direct SDF/Lanczos3
/// rendering for the corner badge so zero double-resampling blur occurs.
pub(crate) fn mapped_for_remote(
    source: &Image<'_>,
    appearance: &RemoteAppearance,
    target_edge: u32,
) -> Option<Image<'static>> {
    let fitted = fit_square_lanczos3(source, target_edge)?;
    let (w, h) = (fitted.width(), fitted.height());
    let mut canvas = RgbaImage::from_raw(w, h, fitted.rgba().to_vec())?;
    let edge = (w.min(h) * 7).div_ceil(16).clamp(6, w.min(h));
    let badge = render_remote_badge(appearance, edge);
    let badge_img = RgbaImage::from_raw(badge.width(), badge.height(), badge.rgba().to_vec())?;
    imageops::overlay(&mut canvas, &badge_img, (w - edge).into(), (h - edge).into());
    Some(Image::new_owned(canvas.into_raw(), w, h))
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
    }
}
