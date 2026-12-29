//! Native app artwork, crisp Lanczos3 resizing, and color-tinted AnyRemote
//! brand mark & corner badge rendering. Only presented remote windows carry a
//! Remote corner badge.
use crate::profiles::RemoteAppearance;
use image::{Rgba, RgbaImage, imageops};
use std::{
    collections::HashMap,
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

/// Renders the AnyRemote Option 2 gradient brand mark (`#C8E66B -> #3AB6DB ->
/// #7454EC`) directly at the exact system-tray pixel edge with zero outer
/// margin (full-bleed squircle) and a slightly larger `1.06x` optical window
/// glyph so the tray icon fills the same crisp visual footprint as native
/// full-bleed tray icons like WeChat.
pub(crate) fn render_brand_tray(edge: u32) -> Image<'static> {
    let edge = edge.clamp(16, 128);
    let mut canvas = RgbaImage::new(edge, edge);
    let size = edge as f32;
    let s = 64.0 / size;
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    const C0: [f32; 3] = [200.0, 230.0, 107.0]; // #C8E66B
    const C1: [f32; 3] = [58.0, 182.0, 219.0]; // #3AB6DB
    const C2: [f32; 3] = [116.0, 84.0, 236.0]; // #7454EC
    const MID: f32 = 0.46;
    const DX: f32 = 0.78;
    const DY: f32 = 0.92;
    const DENOM: f32 = DX * DX + DY * DY;
    const INV_SCALE: f32 = 1.0 / 1.06;

    for y in 0..edge {
        for x in 0..edge {
            let mut r_acc = 0.0f32;
            let mut g_acc = 0.0f32;
            let mut b_acc = 0.0f32;
            let mut a_acc = 0.0f32;
            for &sy in &SUB {
                let py = (y as f32 + sy) * s;
                let v = (py / 64.0).clamp(0.0, 1.0);
                for &sx in &SUB {
                    let px = (x as f32 + sx) * s;
                    let d_bg = sd_rounded_box(px - 32.0, py - 32.0, 32.0, 32.0, 14.0);
                    if d_bg > 0.0 {
                        continue;
                    }
                    let u = (px / 64.0).clamp(0.0, 1.0);
                    let gt = ((u * DX + v * DY) / DENOM).clamp(0.0, 1.0);
                    let mut rgb = if gt <= MID {
                        mix_rgb(C0, C1, gt / MID)
                    } else {
                        mix_rgb(C1, C2, (gt - MID) / (1.0 - MID))
                    };

                    let gx = 32.0 + (px - 32.0) * INV_SCALE;
                    let gy = 32.0 + (py - 32.0) * INV_SCALE;
                    let d_outer = rect_sdf(gx, gy, 12.0, 13.0, 52.0, 51.0, 5.0);
                    let d_title = rect_sdf(gx, gy, 16.0, 17.0, 48.0, 23.0, 1.0);
                    let d_side = rect_sdf(gx, gy, 16.0, 27.0, 23.0, 47.0, 1.0);
                    let d_main = rect_sdf(gx, gy, 27.0, 27.0, 48.0, 47.0, 1.0);
                    let d_holes = d_title.min(d_side).min(d_main);
                    let d_frame = d_outer.max(-d_holes);

                    if d_frame <= 0.0 {
                        rgb = [255.0, 255.0, 255.0];
                    } else if d_title <= 0.0 {
                        rgb = mix_rgb(rgb, [255.0, 255.0, 255.0], 0.58);
                    } else if d_side <= 0.0 {
                        rgb = mix_rgb(rgb, [255.0, 255.0, 255.0], 0.32);
                    }

                    r_acc += rgb[0];
                    g_acc += rgb[1];
                    b_acc += rgb[2];
                    a_acc += 1.0;
                }
            }
            if a_acc > 0.0 {
                let r = (r_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                let g = (g_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                let b = (b_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                let a = ((a_acc / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                canvas.put_pixel(x, y, Rgba([r, g, b, a]));
            }
        }
    }
    Image::new_owned(canvas.into_raw(), edge, edge)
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

/// Renders the color-tinted AnyRemote brand icon for taskbar anchors and
/// desktop views at exact DPI pixel dimensions.
pub(crate) fn render_remote_mark(appearance: &RemoteAppearance, edge: u32) -> Image<'static> {
    let edge = edge.clamp(8, 256);
    render_anyremote_mark(appearance.color_rgb(), edge, false)
}

/// Renders a compact, high-contrast AnyRemote corner badge stamped onto mapped
/// windows of a Remote. Adds a crisp 1px outer dark rim so the badge remains
/// legible over any light, dark, or vivid application icon.
pub(crate) fn render_remote_badge(appearance: &RemoteAppearance, edge: u32) -> Image<'static> {
    let edge = edge.clamp(6, 128);
    render_anyremote_mark(appearance.color_rgb(), edge, true)
}

fn mix_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] * (1.0 - t) + b[0] * t,
        a[1] * (1.0 - t) + b[1] * t,
        a[2] * (1.0 - t) + b[2] * t,
    ]
}

fn is_light_rgb(rgb: [u8; 3]) -> bool {
    0.299 * f32::from(rgb[0]) + 0.587 * f32::from(rgb[1]) + 0.114 * f32::from(rgb[2]) > 186.0
}

/// 4x4 supersampled SDF renderer for the unified AnyRemote brand mark
/// (`apps/desktop/public/mark.svg`), dynamically tinted to any Remote color.
/// Full-size icons follow the exact 64x64 `mark.svg` geometry; small `<= 28px`
/// corner badges snap the outer frame, titlebar divider, and sidebar divider
/// onto exact integer pixel boundaries for razor-sharp 1px lines at 100%-250% DPI.
fn render_anyremote_mark(rgb: [u8; 3], edge: u32, with_contrast_rim: bool) -> Image<'static> {
    let mut canvas = RgbaImage::new(edge, edge);
    let size = edge as f32;
    let margin = if with_contrast_rim {
        0.0
    } else {
        (size * (2.0 / 64.0)).round()
    };
    let half = size * 0.5 - margin;
    let radius = if with_contrast_rim {
        (size * 0.25).clamp(2.0, 6.0)
    } else {
        ((size - 2.0 * margin) * (14.0 / 60.0)).max(2.0)
    };
    let border_w = if with_contrast_rim { 1.0f32 } else { 0.0 };

    let base = [f32::from(rgb[0]), f32::from(rgb[1]), f32::from(rgb[2])];
    let light_bg = is_light_rgb(rgb);
    let ink = if light_bg {
        [24.0f32, 26.0, 30.0]
    } else {
        [255.0f32, 255.0, 255.0]
    };
    let top_rgb = mix_rgb(
        base,
        [255.0, 255.0, 255.0],
        if light_bg { 0.08 } else { 0.18 },
    );
    let bot_rgb = mix_rgb(base, [0.0, 0.0, 0.0], if light_bg { 0.16 } else { 0.22 });
    let title_rgb = mix_rgb(base, ink, if light_bg { 0.22 } else { 0.70 });
    let side_rgb = mix_rgb(base, ink, if light_bg { 0.12 } else { 0.45 });

    let badge_optical = with_contrast_rim && edge <= 28;
    const SUB: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    let aa = 0.08f32;

    // Precompute integer-aligned badge window grid when `badge_optical` is active.
    let u = size / 20.0;
    let bx0 = (size * 0.5 - 6.5 * u).round().max(1.0);
    let bx1 = size - bx0;
    let by0 = (size * 0.5 - 6.5 * u).round().max(1.0);
    let by1 = size - by0;
    let bar = if size >= 26.0 { 2.0f32 } else { 1.0f32 };
    let bix0 = bx0 + bar;
    let bix1 = (bx1 - bar).max(bix0 + 2.0);
    let biy0 = by0 + bar;
    let biy1 = (by1 - bar).max(biy0 + 2.0);
    let div_y0 = (biy0 + (biy1 - biy0) * 0.24)
        .round()
        .clamp(biy0 + 1.0, biy1 - bar - 1.0);
    let div_y1 = div_y0 + bar;
    let div_x0 = (bix0 + (bix1 - bix0) * 0.26)
        .round()
        .clamp(bix0 + 1.0, bix1 - bar - 1.0);
    let div_x1 = div_x0 + bar;
    let b_outer_r = (1.8 * u).clamp(1.0, 3.0);
    let b_inner_r = (0.2 * u).max(0.1);

    for y in 0..edge {
        for x in 0..edge {
            let px0 = x as f32 + 0.5 - size * 0.5;
            let py0 = y as f32 + 0.5 - size * 0.5;
            let d_bg = sd_rounded_box(px0, py0, half, half, radius);
            let outer_cov = smoothstep(0.45, -0.45, d_bg);
            if outer_cov <= 0.001 {
                continue;
            }

            // Diagonal gradient matching mark.svg (x2=0.65, y2=1.0).
            let gx = (x as f32 + 0.5) / size.max(1.0);
            let gy = (y as f32 + 0.5) / size.max(1.0);
            let gt = ((gx * 0.65 + gy) / 1.4225).clamp(0.0, 1.0);
            let mut bg = mix_rgb(top_rgb, bot_rgb, gt);

            if with_contrast_rim {
                let rim_t = smoothstep(-border_w - 0.35, -border_w + 0.35, d_bg);
                bg = mix_rgb(bg, [16.0, 16.0, 16.0], rim_t * 0.72);
            }

            let mut acc = [0.0f32; 3];
            for &oy in &SUB {
                let py = y as f32 + oy;
                for &ox in &SUB {
                    let px = x as f32 + ox;
                    let (d_frame, d_title, d_side) = if badge_optical {
                        let outer = rect_sdf(px, py, bx0, by0, bx1, by1, b_outer_r);
                        let dt = rect_sdf(px, py, bix0, biy0, bix1, div_y0, b_inner_r);
                        let ds = rect_sdf(px, py, bix0, div_y1, div_x0, biy1, b_inner_r);
                        let dm = rect_sdf(px, py, div_x1, div_y1, bix1, biy1, b_inner_r);
                        let holes = dt.min(ds).min(dm);
                        (outer.max(-holes), dt, ds)
                    } else {
                        let s = 64.0 / size.max(1.0);
                        let sx = px * s;
                        let sy = py * s;
                        let outer = rect_sdf(sx, sy, 12.0, 13.0, 52.0, 51.0, 5.0);
                        let dt = rect_sdf(sx, sy, 16.0, 17.0, 48.0, 23.0, 1.0);
                        let ds = rect_sdf(sx, sy, 16.0, 27.0, 23.0, 47.0, 1.0);
                        let dm = rect_sdf(sx, sy, 27.0, 27.0, 48.0, 47.0, 1.0);
                        let holes = dt.min(ds).min(dm);
                        (outer.max(-holes) / s, dt / s, ds / s)
                    };

                    let mut sample = bg;
                    let c_title = smoothstep(aa, -aa, d_title);
                    if c_title > 0.0 {
                        sample = mix_rgb(sample, title_rgb, c_title);
                    }
                    let c_side = smoothstep(aa, -aa, d_side);
                    if c_side > 0.0 {
                        sample = mix_rgb(sample, side_rgb, c_side);
                    }
                    let c_frame = smoothstep(aa, -aa, d_frame);
                    if c_frame > 0.0 {
                        sample = mix_rgb(sample, ink, c_frame);
                    }
                    acc[0] += sample[0];
                    acc[1] += sample[1];
                    acc[2] += sample[2];
                }
            }
            let r = (acc[0] * (1.0 / 16.0)).round().clamp(0.0, 255.0) as u8;
            let g = (acc[1] * (1.0 / 16.0)).round().clamp(0.0, 255.0) as u8;
            let b = (acc[2] * (1.0 / 16.0)).round().clamp(0.0, 255.0) as u8;
            let a = (outer_cov * 255.0).round().clamp(0.0, 255.0) as u8;
            canvas.put_pixel(x, y, Rgba([r, g, b, a]));
        }
    }
    Image::new_owned(canvas.into_raw(), edge, edge)
}

fn rect_sdf(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.05);
    let hy = ((y1 - y0) * 0.5).max(0.05);
    sd_rounded_box(px - cx, py - cy, hx, hy, r)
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
    let app_edge = ((u64::from(target_edge) * 11 + 6) / 12).clamp(1, u64::from(target_edge)) as u32;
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
    Some(Image::new_owned(
        canvas.into_raw(),
        target_edge,
        target_edge,
    ))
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
    imageops::overlay(
        &mut canvas,
        &badge_img,
        (w - edge).into(),
        (h - edge).into(),
    );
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
    use crate::profiles::PRESET_COLORS;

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
    fn per_remote_mark_and_badge_reflect_color_choices() {
        let emerald = RemoteAppearance {
            color: "emerald".into(),
            ..Default::default()
        };
        let rose = RemoteAppearance {
            color: "rose".into(),
            ..Default::default()
        };
        let mark_a = render_remote_mark(&emerald, 48);
        let mark_b = render_remote_mark(&rose, 48);
        assert_eq!((mark_a.width(), mark_a.height()), (48, 48));
        assert_ne!(mark_a.rgba(), mark_b.rgba());

        let base = [240, 240, 240, 255].repeat(128 * 128);
        let src = Image::new(&base, 128, 128);
        let badged_a = mapped_for_remote(&src, &emerald, 48).unwrap();
        let badged_b = mapped_for_remote(&src, &rose, 48).unwrap();
        assert_eq!((badged_a.width(), badged_a.height()), (48, 48));
        assert_ne!(badged_a.rgba(), badged_b.rgba());
        // Source app icon is gently inset (~92%) on the left, slightly above
        // vertical center (y = margin / 3 = 1px at 48px) so the bottom-right
        // badge hangs naturally while the app stays optically full-sized.
        let top_edge_alpha = badged_a.rgba()[3];
        let app_top_left_alpha = badged_a.rgba()[(48 * 4) + 3];
        let top_right_alpha = badged_a.rgba()[(47 * 4) + 3];
        let bottom_left_alpha = badged_a.rgba()[(47 * 48 * 4) + 3];
        assert_eq!(top_edge_alpha, 0);
        assert_eq!(app_top_left_alpha, 255);
        assert_eq!(top_right_alpha, 0);
        assert_eq!(bottom_left_alpha, 0);
    }

    #[test]
    fn small_corner_badges_render_crisp_anyremote_mark_across_palette() {
        for &(color, _) in PRESET_COLORS {
            let appearance = RemoteAppearance {
                color: color.into(),
                ..Default::default()
            };
            for edge in [15, 20] {
                let badge = render_remote_badge(&appearance, edge);
                let white_pixels = badge
                    .rgba()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[3] == 255 && px[0] >= 250 && px[1] >= 250 && px[2] >= 250)
                    .count();
                assert!(
                    white_pixels >= 24,
                    "AnyRemote badge ({color}) at {edge}px should have crisp full-white frame lines, got {white_pixels}"
                );
            }
        }
    }
}
