//! Windows can put a 96-DPI effect plate on top of a per-monitor-sized drag
//! bitmap. Read its original pixels, including the application's caption and
//! operation glyph. Only correct the standard, fully outlined Windows plate.
use image::{
    RgbaImage,
    imageops::{self, FilterType},
};

pub(super) struct EffectPlate {
    left: u32,
    pixels: RgbaImage,
}

impl EffectPlate {
    pub fn read(size: [u32; 2], bgra: &[u8]) -> Option<Self> {
        let [w, h] = size.map(|n| n as usize);
        if w < 32 || h < 32 || bgra.len() != w.checked_mul(h)?.checked_mul(4)? {
            return None;
        }
        let pixel = |x: usize, y: usize| -> &[u8] { &bgra[(y * w + x) * 4..(y * w + x + 1) * 4] };
        // At six physical pixels below its rounded top the 1x native
        // outline is straight. Require a single isolated span on that row.
        let row = bgra[6 * w * 4..7 * w * 4].as_chunks::<4>().0.iter();
        let left = row.clone().position(|v| v[3] != 0)?;
        let right = row.clone().rposition(|v| v[3] != 0)?;
        let width = right - left + 1;
        let height = match width {
            32 => 32,
            37..=512 => 37,
            _ => return None,
        };
        if height > h || !row.skip(left).take(width).all(|v| v[3] == 255) {
            return None;
        }
        let border = pixel(left, 6);
        let fill = pixel(left + 1, 6);
        if border == fill || fill != pixel(right - 1, 6) || border != pixel(right, 6) {
            return None;
        }
        // Both long edges and both straight runs of the caps must be intact.
        // A larger plate, a plain application bitmap, or overlapping content
        // at the top fails this check and retains its original presentation.
        if !(left + 6..=right - 6).all(|x| pixel(x, 0) == border && pixel(x, height - 1) == border)
            || !(6..height - 6).all(|y| pixel(left, y) == border && pixel(right, y) == border)
            || pixel(left, 0)[3] != 0
            || pixel(right, 0)[3] != 0
            || !(1..6).any(|x| (1..255).contains(&pixel(left + x, 0)[3]))
            || !(left + 6..=right - 6).all(|x| pixel(x, 6) == fill)
        {
            return None;
        }
        let mut pixels = RgbaImage::new(width as u32, height as u32);
        let mut has_contents = false;
        for (x, y, out) in pixels.enumerate_pixels_mut() {
            let x = x as usize;
            let y = y as usize;
            // At the two lower corners the application's bitmap can already
            // be visible through the rounded border. Use the matching top
            // corner's premultiplied chrome, never the underlying artwork.
            let corner = y >= height - 6 && (x < 6 || x >= width - 6);
            let source = pixel(left + x, if corner { height - 1 - y } else { y });
            out.0.copy_from_slice(source);
            has_contents |= (6..width - 6).contains(&x)
                && (7..height - 6).contains(&y)
                && source != fill
                && source != border;
        }
        has_contents.then_some(Self {
            left: left as u32,
            pixels,
        })
    }
}

/// The unmodified composite and its original pointer anchor are retained for
/// crossings back to a 100% monitor without another remote frame.
pub(super) struct PlateScene {
    pub origin: [i32; 2],
    body: RgbaImage,
    plate: EffectPlate,
    native: [u32; 2],
}

impl PlateScene {
    pub fn new(
        size: [u32; 2],
        pixels: &[u8],
        origin: [i32; 2],
        native: [u32; 2],
        plate: EffectPlate,
    ) -> Option<Self> {
        Some(Self {
            origin,
            body: RgbaImage::from_raw(size[0], size[1], pixels.to_vec())?,
            plate,
            native,
        })
    }

    pub fn render(&self, dpi: u32) -> Option<(RgbaImage, [i32; 2])> {
        let src = &self.plate.pixels;
        let scaled = |n: u32, axis: usize| {
            let extent = if axis == 0 {
                self.body.width()
            } else {
                self.body.height()
            };
            (f64::from(n) * f64::from(extent) / f64::from(self.native[axis])).round() as i32
        };
        let dip = |n: u32| ((u64::from(n) * u64::from(dpi) + 48) / 96) as i32;
        let (w, h) = (dip(src.width()), dip(src.height()));
        let original_h = scaled(src.height(), 1);
        if h <= original_h || w <= scaled(src.width(), 0) {
            return None;
        }
        // Grow upward from the existing lower edge and keep the horizontal
        // centre. The enlarged opaque interior covers the original plate.
        let left = scaled(self.plate.left, 0) + (scaled(src.width(), 0) - w) / 2;
        let top = original_h - h;
        let min = [left.min(0), top.min(0)];
        let width = (left + w).max(self.body.width() as i32) - min[0];
        let height = self.body.height() as i32 - min[1];
        if u64::try_from(width).ok()? * u64::try_from(height).ok()? > 16 * 1024 * 1024 {
            return None;
        }
        let mut out = RgbaImage::new(width as u32, height as u32);
        imageops::replace(&mut out, &self.body, i64::from(-min[0]), i64::from(-min[1]));
        let enlarged = imageops::resize(src, w as u32, h as u32, FilterType::Triangle);
        for (x, y, fg) in enlarged.enumerate_pixels() {
            let dst = out.get_pixel_mut((left - min[0]) as u32 + x, (top - min[1]) as u32 + y);
            let remainder = 255 - u16::from(fg[3]);
            for (bg, channel) in dst.0.iter_mut().zip(fg.0) {
                *bg = channel.saturating_add(((u16::from(*bg) * remainder + 127) / 255) as u8);
            }
        }
        Some((
            out,
            [
                self.origin[0].saturating_add(min[0]),
                self.origin[1].saturating_add(min[1]),
            ],
        ))
    }

    pub fn original(&self) -> &RgbaImage {
        &self.body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    // Same geometry as the 1x native caption and the square forbidden badge.
    fn composite(width: u32, height: u32) -> RgbaImage {
        let mut image = RgbaImage::new(128, 56);
        let left = (128 - width) / 2;
        for y in 0..height {
            for x in 0..width {
                let edge = x.min(width - 1 - x);
                let cap = y.min(height - 1 - y);
                let value = match (cap, edge) {
                    (0, 0) => [0; 4],
                    (0, 1..=5) => [32, 32, 32, 64],
                    (0, _) | (_, 0) => [160, 160, 160, 255],
                    _ if (12..19).contains(&x) && (12..19).contains(&y) => [14, 53, 81, 255],
                    _ => [248, 248, 248, 255],
                };
                image.put_pixel(left + x, y, Rgba(value));
            }
        }
        for x in 0..128 {
            image.put_pixel(x, 44, Rgba([5, 20, 77, 255]));
        }
        image
    }

    #[test]
    fn effect_follows_monitor_dpi_and_preserves_dragged_content() {
        for (w, h) in [(75, 37), (32, 32)] {
            let body = composite(w, h);
            let size = [128, 56];
            let plate = EffectPlate::read(size, &body).unwrap();
            let scene = PlateScene::new(size, &body, [-64, 7], size, plate).unwrap();
            assert!(scene.render(96).is_none());
            for dpi in [192, 144, 192] {
                let (result, origin) = scene.render(dpi).unwrap();
                let grow = (h * dpi + 48) / 96 - h;
                assert_eq!(origin[1], 7 - grow as i32);
                assert_eq!(result.height(), 56 + grow);
                let dx = (-64 - origin[0]) as u32;
                for x in 0..128 {
                    assert_eq!(result.get_pixel(x + dx, 44 + grow), body.get_pixel(x, 44));
                }
                let width = (w * dpi + 48) / 96;
                let row = result.rows().nth((8 * dpi / 96) as usize).unwrap();
                assert_eq!(row.filter(|p| p[3] != 0).count(), width as usize);
                assert!(result.pixels().any(|p| p.0 == [14, 53, 81, 255]));
            }
            assert!(scene.render(96).is_none());
            assert_eq!(scene.original(), &body);
        }
    }

    #[test]
    fn skips_other_artwork_and_a_badge_already_at_display_scale() {
        let mut body = composite(75, 37);
        let enlarged = imageops::resize(&body, 256, 112, FilterType::Nearest);
        assert!(EffectPlate::read([256, 112], &enlarged).is_none());
        let plate = EffectPlate::read([128, 56], &body).unwrap();
        let scene = PlateScene::new([256, 112], &enlarged, [0, 0], [128, 56], plate).unwrap();
        assert!(scene.render(192).is_none());
        body.put_pixel(63, 36, Rgba([5, 20, 77, 255]));
        assert!(EffectPlate::read([128, 56], &body).is_none());
    }
}
