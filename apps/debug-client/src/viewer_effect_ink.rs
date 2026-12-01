//! Redraw the ink of known Windows drag hints on the final physical pixel grid.
//! The OS may bake a small, filtered hint into an otherwise high-DPI drag image.
use std::borrow::Cow;
use windows::{
    Win32::{Foundation::RECT, Graphics::Gdi::*},
    core::w,
};

#[derive(Clone, Copy, PartialEq)]
enum Effect {
    Move,
    Forbidden,
}

// Normalized 8-bit ink coverage from the two standard Windows plates. Compare
// the whole interior, including the empty margins. A custom image or localized
// caption keeps its original pixels. Neither reference is used for drawing.
const MOVE: &[u8; 63 * 24] = include_bytes!("drag_effects/move.a8");
const FORBIDDEN: &[u8; 20 * 19] = include_bytes!("drag_effects/forbidden.a8");

struct Hint {
    effect: Effect,
    left: usize,
    width: usize,
    height: usize,
    paper: u8,
    ink: u8,
}

impl Hint {
    fn read(size: [u32; 2], bytes: &[u8]) -> Option<Self> {
        let [w, h] = size.map(|n| n as usize);
        let pixels = bytes.as_chunks::<4>().0;
        if w < 32 || h < 32 || w.checked_mul(h)? != pixels.len() {
            return None;
        }
        let at = |x, y| pixels[y * w + x];
        let row = &pixels[6 * w..7 * w];
        let left = row.iter().position(|p| p[3] != 0)?;
        let right = row.iter().rposition(|p| p[3] != 0)?;
        let width = right - left + 1;
        let (effect, height, signature): (_, usize, &[u8]) = match width {
            32 => (Effect::Forbidden, 32, FORBIDDEN),
            75 => (Effect::Move, 37, MOVE),
            _ => return None,
        };
        let border = at(left, 6);
        let fill = at(left + 1, 6);
        if height > h
            || border == fill
            || fill[3] != 255
            || border[3] != 255
            || fill[0] != fill[1]
            || fill[1] != fill[2]
            || at(left, 0)[3] != 0
            || at(right, 0)[3] != 0
            || !(left + 6..=right - 6).all(|x| at(x, 0) == border && at(x, height - 1) == border)
            || !(6..height - 6).all(|y| at(left, y) == border && at(right, y) == border)
            || !(left + 1..right).all(|x| at(x, 6) == fill)
        {
            return None;
        }

        let paper = fill[0];
        let interior = (7..height - 6).flat_map(|y| (left + 6..=right - 6).map(move |x| at(x, y)));
        if !interior
            .clone()
            .all(|[b, g, r, a]| a == 255 && b == g && g == r)
        {
            return None;
        }
        let ink = interior
            .clone()
            .map(|p| p[0])
            .max_by_key(|v| v.abs_diff(paper))?;
        let contrast = u32::from(ink.abs_diff(paper));
        if contrast < 96 {
            return None;
        }
        if !interior.zip(signature).all(|(pixel, &reference)| {
            let alpha = 255 * u32::from(pixel[0].abs_diff(paper)) / contrast;
            alpha.abs_diff(u32::from(reference)) <= 16
        }) {
            return None;
        }
        Some(Self {
            effect,
            left,
            width,
            height,
            paper,
            ink,
        })
    }
}

fn segment(x: f64, y: f64, a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let t = (((x - a[0]) * dx + (y - a[1]) * dy) / (dx * dx + dy * dy)).clamp(0., 1.);
    (x - a[0] - t * dx).hypot(y - a[1] - t * dy)
}

fn symbol(effect: Effect, x: f64, y: f64) -> bool {
    match effect {
        Effect::Forbidden => {
            let r = (x - 15.5).hypot(y - 15.5);
            (r - 6.0).abs() <= 0.83 || segment(x, y, [11.4, 19.6], [19.6, 11.4]) <= 0.83
        }
        Effect::Move => {
            segment(x, y, [11.25, 23.25], [22., 12.75]) <= 0.82
                || ((14.0..23.0).contains(&x) && (12.0..13.6).contains(&y))
                || ((21.4..23.0).contains(&x) && (12.0..21.0).contains(&y))
        }
    }
}

// Draw into an opaque grayscale DIB. This also works on monitors whose
// subpixel order differs from the monitor where Windows created the drag.
fn move_caption(width: i32, height: i32, em: i32) -> Option<Vec<u8>> {
    // SAFETY: the memory DC, selected font and DIB are private for this call.
    // Restore both selections before destroying the objects. GdiFlush precedes
    // the only CPU access to the DIB after drawing.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let bitmap =
            super::Bitmap(CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut ptr, None, 0).ok()?);
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let font = CreateFontW(
            -em,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        if font.is_invalid() {
            let _ = DeleteDC(dc);
            return None;
        }
        let old_bmp = SelectObject(dc, bitmap.0.into());
        let old_font = SelectObject(dc, font.into());
        let result = (|| {
            if old_bmp.is_invalid() || old_font.is_invalid() {
                return None;
            }
            let count = width as usize * height as usize;
            std::ptr::write_bytes(ptr.cast::<u8>(), 255, count * 4);
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            let mut text = (*b"Move").map(u16::from);
            let drawn = DrawTextW(
                dc,
                &mut text,
                &mut rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if drawn == 0 || !GdiFlush().as_bool() {
                return None;
            }
            let pixels = std::slice::from_raw_parts(ptr.cast::<[u8; 4]>(), count);
            Some(pixels.iter().map(|p| 255 - p[0]).collect())
        })();
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        result
    }
}

pub(super) fn rasterize(native: [u32; 2], source: &[u8], size: [u32; 2], out: &mut Cow<'_, [u8]>) {
    let Some(hint) = Hint::read(native, source) else {
        return;
    };
    let sx = f64::from(size[0]) / f64::from(native[0]);
    let sy = f64::from(size[1]) / f64::from(native[1]);
    let px = |x: usize| (((hint.left + x) as f64) * sx).round() as usize;
    let py = |y: usize| ((y as f64) * sy).round() as usize;
    // Keep the captured raster for a thumbnail or an excessively magnified view.
    if !(0.5..=4.).contains(&sx) || !(0.5..=4.).contains(&sy) {
        return;
    }
    let tx = px(29);
    let ty = py(7);
    let tw = px(69) - tx;
    let th = py(30) - ty;
    let caption = if hint.effect == Effect::Move {
        let Some(mask) = move_caption(tw as i32, th as i32, (14. * sy).round() as i32) else {
            return;
        };
        Some(mask)
    } else {
        None
    };
    let bytes = out.to_mut();
    for y in py(7)..py(hint.height - 6) {
        for x in px(6)..px(hint.width - 6) {
            let alpha = if let Some(mask) = caption
                .as_ref()
                .filter(|_| x >= tx && x < tx + tw && y >= ty && y < ty + th)
            {
                f64::from(mask[(y - ty) * tw + x - tx]) / 255.
            } else if x < px(26) {
                // Area coverage at the destination resolution. Only the analytic
                // paths are sampled; no source glyph pixels enter the rasterizer.
                let mut covered = 0;
                for by in 0..4 {
                    for bx in 0..4 {
                        let u = (x as f64 + (f64::from(bx) + 0.5) / 4.) / sx - hint.left as f64;
                        let v = (y as f64 + (f64::from(by) + 0.5) / 4.) / sy;
                        covered += u32::from(symbol(hint.effect, u, v));
                    }
                }
                f64::from(covered) / 16.
            } else {
                0.0
            };
            let gray = (f64::from(hint.paper)
                + (f64::from(hint.ink) - f64::from(hint.paper)) * alpha)
                .round() as u8;
            let i = (y * size[0] as usize + x) * 4;
            bytes[i..i + 3].fill(gray);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Put the captured hint over a coloured drag body at a nonzero offset.
    fn scene(effect: Effect) -> ([u32; 2], Vec<u8>) {
        let (width, height, coverage): (_, usize, &[u8]) = match effect {
            Effect::Move => (75, 37, MOVE),
            Effect::Forbidden => (32, 32, FORBIDDEN),
        };
        let mut image = vec![0; 100 * 50 * 4];
        for y in 0..50 {
            for x in 0..100 {
                let i = (y * 100 + x) * 4;
                if y >= height {
                    image[i..i + 4].copy_from_slice(&[50, 99, 30, 177]);
                }
                if y >= height || !(10..10 + width).contains(&x) {
                    continue;
                }
                let u = x - 10;
                let corner = (u < 3 || u >= width - 3) && (y < 3 || y >= height - 3);
                if corner {
                    continue;
                }
                let gray = if u == 0 || u + 1 == width || y == 0 || y + 1 == height {
                    221
                } else if (6..width - 6).contains(&u) && (7..height - 6).contains(&y) {
                    252 - (u16::from(coverage[(y - 7) * (width - 12) + u - 6]) * 252 / 255) as u8
                } else {
                    252
                };
                image[i..i + 4].copy_from_slice(&[gray, gray, gray, 255]);
            }
        }
        ([100, 50], image)
    }

    #[test]
    fn native_plate_bounds_and_body_stay_exact_while_strokes_are_rasterized() {
        for effect in [Effect::Move, Effect::Forbidden] {
            let (size, captured) = scene(effect);
            let hint = Hint::read(size, &captured).unwrap();
            let mut pixels = Cow::Borrowed(captured.as_slice());
            rasterize(size, &captured, size, &mut pixels);
            let mut changes = Vec::new();
            for (i, (src, dst)) in captured
                .as_chunks::<4>()
                .0
                .iter()
                .zip(pixels.as_chunks::<4>().0)
                .enumerate()
            {
                if src != dst {
                    let (x, y) = (i % 100, i / 100);
                    assert!((hint.left + 6..hint.left + hint.width - 6).contains(&x));
                    assert!((7..hint.height - 6).contains(&y));
                    assert_eq!(src[3], dst[3]);
                    changes.push(x - hint.left);
                }
            }
            assert!(changes.iter().filter(|x| **x < 26).count() > 20);
            if effect == Effect::Move {
                assert!(changes.iter().filter(|x| **x >= 30).count() > 40);
            }
        }
    }

    #[test]
    fn another_caption_or_symbol_in_the_same_frame_is_preserved() {
        for (effect, x) in [(Effect::Move, 44), (Effect::Forbidden, 13)] {
            let (size, mut captured) = scene(effect);
            let i = (18 * 100 + 10 + x) * 4;
            captured[i..i + 3].copy_from_slice(&[135, 135, 135]);
            let mut pixels = Cow::Borrowed(captured.as_slice());
            rasterize(size, &captured, size, &mut pixels);
            assert!(matches!(pixels, Cow::Borrowed(_)));
        }
    }

    #[test]
    fn scaled_view_rasterizes_the_caption_after_projection() {
        let (size, captured) = scene(Effect::Move);
        let mut native = Cow::Borrowed(captured.as_slice());
        rasterize(size, &captured, size, &mut native);
        let enlarge = |bytes: &[u8]| {
            let image = image::RgbaImage::from_raw(100, 50, bytes.to_vec()).unwrap();
            image::imageops::resize(&image, 200, 100, image::imageops::FilterType::Triangle)
                .into_raw()
        };
        let enlarged = enlarge(&native);
        let unretouched = enlarge(&captured);
        let mut projected = Cow::Borrowed(unretouched.as_slice());
        rasterize(size, &captured, [200, 100], &mut projected);
        // y=80 is inside the underlying body, far from the caption.
        assert_eq!(&projected[80 * 200 * 4..], &unretouched[80 * 200 * 4..]);
        let mut text_diff = 0;
        for y in 20..54 {
            for x in 80..156 {
                let i = (y * 200 + x) * 4;
                text_diff += usize::from(projected[i] != enlarged[i]);
            }
        }
        assert!(text_diff > 100, "glyphs were only stretched");
    }
}
