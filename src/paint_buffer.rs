//! A carrier reuses its presentation bitmap until its physical size changes.
use anyhow::{Result, ensure};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::{
    Foundation::{HWND, POINT, SIZE},
    UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
};

/// A top-down premultiplied BGRA bitmap. Unlike a compatible GDI bitmap,
/// this preserves the surface's alpha channel all the way to the compositor.
pub struct LayeredBuffer {
    pub dc: HDC,
    bitmap: HBITMAP,
    original: HGDIOBJ,
    pixels: *mut u8,
    pub size: [i32; 2],
}
impl LayeredBuffer {
    pub fn pixels(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            )
        }
    }
    pub fn fill(&mut self, pixel: [u8; 4]) {
        unsafe {
            let _ = GdiFlush();
            let bytes = std::slice::from_raw_parts_mut(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            );
            for p in bytes.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&pixel);
            }
        }
    }
    pub fn fill_rows(&mut self, pixel: [u8; 4], start: i32) {
        unsafe {
            let _ = GdiFlush();
            let offset = start.clamp(0, self.size[1]) as usize * self.size[0] as usize * 4;
            let n = self.size[0] as usize * self.size[1] as usize * 4;
            let bytes = std::slice::from_raw_parts_mut(self.pixels.add(offset), n - offset);
            for p in bytes.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&pixel);
            }
        }
    }
    /// Copy a complete premultiplied image into a physical client rectangle.
    /// Coordinates are half-open; an exact-size copy retains every edge pixel.
    pub fn image(&mut self, bgra: &[u8], source: [u32; 2], rect: [i32; 4]) -> Result<()> {
        ensure!(
            bgra.len() == byte_len(source[0], source[1])?,
            "image byte count differs"
        );
        let [x, y, w, h] = rect;
        ensure!(
            x >= 0
                && y >= 0
                && w > 0
                && h > 0
                && i64::from(x) + i64::from(w) <= i64::from(self.size[0])
                && i64::from(y) + i64::from(h) <= i64::from(self.size[1]),
            "image rectangle outside presentation"
        );
        unsafe {
            let _ = GdiFlush();
            let target = std::slice::from_raw_parts_mut(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            );
            for row in 0..h as usize {
                let from = row * source[1] as usize / h as usize * source[0] as usize * 4;
                let to = ((y as usize + row) * self.size[0] as usize + x as usize) * 4;
                if w as u32 == source[0] {
                    target[to..to + w as usize * 4]
                        .copy_from_slice(&bgra[from..from + w as usize * 4]);
                } else {
                    for col in 0..w as usize {
                        let a = from + col * source[0] as usize / w as usize * 4;
                        let b = to + col * 4;
                        target[b..b + 4].copy_from_slice(&bgra[a..a + 4]);
                    }
                }
            }
        }
        Ok(())
    }
    pub fn opaque(&mut self, bounds: [i32; 4]) {
        unsafe {
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts_mut(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            );
            for y in bounds[1].max(0)..bounds[3].min(self.size[1]) {
                for x in bounds[0].max(0)..bounds[2].min(self.size[0]) {
                    pixels[(y as usize * self.size[0] as usize + x as usize) * 4 + 3] = 255;
                }
            }
        }
    }
    pub fn new(size: [i32; 2]) -> Result<Self> {
        ensure!(size[0] > 0 && size[1] > 0, "empty layered surface");
        byte_len(size[0] as u32, size[1] as u32)?;
        unsafe {
            let dc = CreateCompatibleDC(None);
            ensure!(!dc.0.is_null(), "create layered DC");
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size[0],
                    biHeight: -size[1],
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
                    Ok(bitmap) => bitmap,
                    Err(e) => {
                        let _ = DeleteDC(dc);
                        return Err(e.into());
                    }
                };
            let original = SelectObject(dc, bitmap.into());
            Ok(Self {
                dc,
                bitmap,
                original,
                pixels: pixels.cast(),
                size,
            })
        }
    }
    pub fn update(&mut self, bgra: &[u8], source: [u32; 2]) -> Result<()> {
        let expected = byte_len(source[0], source[1])?;
        ensure!(bgra.len() == expected, "layered frame size mismatch");
        unsafe {
            let target = std::slice::from_raw_parts_mut(
                self.pixels,
                (self.size[0] as usize) * (self.size[1] as usize) * 4,
            );
            if self.size == [source[0] as i32, source[1] as i32] {
                target.copy_from_slice(bgra);
            } else {
                // Nearest-neighbor scaling preserves premultiplied alpha. All
                // pixels are written; no previous surface can leak through.
                for y in 0..self.size[1] as usize {
                    for x in 0..self.size[0] as usize {
                        let a = (y * source[1] as usize / self.size[1] as usize
                            * source[0] as usize
                            + x * source[0] as usize / self.size[0] as usize)
                            * 4;
                        let b = (y * self.size[0] as usize + x) * 4;
                        target[b..b + 4].copy_from_slice(&bgra[a..a + 4]);
                    }
                }
            }
        }
        Ok(())
    }
    pub fn draw_opaque(&mut self, draw: impl FnOnce(HDC) -> Result<[i32; 4]>) -> Result<()> {
        let bounds = draw(self.dc)?;
        // GDI text has no alpha; repair only the opaque overlay it filled.
        self.opaque(bounds);
        Ok(())
    }
    pub fn present(&self, hwnd: HWND) -> Result<()> {
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&SIZE {
                    cx: self.size[0],
                    cy: self.size[1],
                }),
                Some(self.dc),
                Some(&POINT::default()),
                Default::default(),
                Some(&BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                }),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }
}
fn byte_len(w: u32, h: u32) -> Result<usize> {
    let max = anyremote_probe::frame_limits::MAX_DIMENSION;
    ensure!(
        w > 0 && h > 0 && w <= max && h <= max,
        "invalid presentation dimensions"
    );
    Ok(w as usize * h as usize * 4)
}
impl Drop for LayeredBuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.original);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn main_image_retains_all_four_edges_and_alpha_beside_opaque_status() {
        let mut b = LayeredBuffer::new([7, 6]).unwrap();
        b.fill([24, 27, 35, 255]);
        let image: Vec<u8> = (0u8..60).collect();
        b.image(&image, [5, 3], [1, 1, 5, 3]).unwrap();
        // Status drawing must not turn the image's transparent edge opaque.
        b.opaque([0, 4, 7, 6]);
        for y in 0..3usize {
            for x in 0..5usize {
                let to = ((y + 1) * 7 + x + 1) * 4;
                let from = (y * 5 + x) * 4;
                assert_eq!(&b.pixels()[to..to + 4], &image[from..from + 4]);
            }
        }
        assert_eq!(&b.pixels()[..4], &[24, 27, 35, 255]);
        assert!(b.image(&image, [5, 3], [3, 0, 5, 3]).is_err());
    }
    #[test]
    fn alpha_survives_resize_and_gdi_overlay_without_old_pixels() {
        let mut buffer = LayeredBuffer::new([4, 2]).unwrap();
        let source = [0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 64, 128, 255, 255, 255, 255];
        buffer.update(&source, [2, 2]).unwrap();
        let read = |buffer: &LayeredBuffer| unsafe {
            std::slice::from_raw_parts(buffer.pixels, 32).to_vec()
        };
        assert_eq!(
            &read(&buffer)[..16],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 255]
        );
        assert_eq!(&read(&buffer)[16..24], &[0, 0, 64, 128, 0, 0, 64, 128]);
        buffer
            .draw_opaque(|dc| {
                unsafe {
                    let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0xff));
                    FillRect(
                        dc,
                        &windows::Win32::Foundation::RECT {
                            left: 0,
                            top: 0,
                            right: 1,
                            bottom: 1,
                        },
                        brush,
                    );
                    let _ = DeleteObject(brush.into());
                }
                Ok([0, 0, 1, 1])
            })
            .unwrap();
        assert_eq!(&read(&buffer)[..4], &[0, 0, 255, 255]);
        assert_eq!(&read(&buffer)[4..8], &[0, 0, 0, 0]);
        buffer.update(&[0; 16], [2, 2]).unwrap();
        assert_eq!(read(&buffer), vec![0; 32]);
        assert!(buffer.update(&[0; 12], [2, 2]).is_err());
        assert!(LayeredBuffer::new([i32::MAX, 2]).is_err());
    }
}
