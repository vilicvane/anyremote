//! Owned DWM previews for launcher tabs, bounded by the Shell's requested size.
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, ERROR_SUCCESS},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
            HBITMAP,
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    },
    core::{Error, PCWSTR, Result, w},
};

const LIGHT_BACKGROUND: [u8; 3] = [248, 250, 252];
const DARK_BACKGROUND: [u8; 3] = [32, 32, 32];

fn read_personalize_dword(value_name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: reads an optional REG_DWORD from HKCU into our stack variable.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            value_name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
}

fn background_for_light_theme(light: bool) -> [u8; 3] {
    if light {
        LIGHT_BACKGROUND
    } else {
        DARK_BACKGROUND
    }
}

/// Matches the Windows taskbar hover card theme (`SystemUsesLightTheme`,
/// falling back to `AppsUseLightTheme` on older Windows builds).
fn taskbar_background() -> [u8; 3] {
    let light = read_personalize_dword(w!("SystemUsesLightTheme"))
        .or_else(|| read_personalize_dword(w!("AppsUseLightTheme")))
        .is_none_or(|value| value != 0);
    background_for_light_theme(light)
}

/// An exclusively owned DIB. The handle remains valid until this value is dropped.
pub struct Bitmap {
    handle: HBITMAP,
}

impl Bitmap {
    /// Keep the remote aspect ratio, including portrait and ultrawide sources.
    /// Never enlarge the catalog capture into a larger intermediary DIB.
    pub fn from_thumbnail(
        image: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        Self::from_thumbnail_with_background(image, max_width, max_height, taskbar_background())
    }

    fn from_thumbnail_with_background(
        image: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        background: [u8; 3],
    ) -> Result<Self> {
        let (sw, sh) = (image.width(), image.height());
        if !(1..=anyremote_session::MAX_THUMBNAIL_WIDTH).contains(&sw)
            || !(1..=anyremote_session::MAX_THUMBNAIL_HEIGHT).contains(&sh)
            || image.rgba().len() != (sw * sh * 4) as usize
            || max_width == 0
            || max_height == 0
        {
            return Err(Error::new(E_INVALIDARG, "Invalid thumbnail dimensions"));
        }
        let scale = (f64::from(max_width) / f64::from(sw))
            .min(f64::from(max_height) / f64::from(sh))
            .min(1.0);
        let width = (f64::from(sw) * scale)
            .round()
            .clamp(1.0, f64::from(max_width)) as u32;
        let height = (f64::from(sh) * scale)
            .round()
            .clamp(1.0, f64::from(max_height)) as u32;
        let (bitmap, bits) = Self::allocate(width, height)?;
        // SAFETY: allocate returns a top-down 32-bit DIB with width*height pixels.
        let output = unsafe { std::slice::from_raw_parts_mut(bits, (width * height * 4) as usize) };
        if width == sw && height == sh {
            for (dst, src) in output
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(image.rgba().as_chunks::<4>().0)
            {
                let a = f64::from(src[3]) / 255.0;
                let rgb: [u8; 3] = std::array::from_fn(|channel| {
                    (f64::from(src[channel]) * a + f64::from(background[channel]) * (1.0 - a))
                        .round() as u8
                });
                *dst = [rgb[2], rgb[1], rgb[0], 255];
            }
            return Ok(bitmap);
        }
        let x_scale = f64::from(sw) / f64::from(width);
        let y_scale = f64::from(sh) / f64::from(height);
        for y in 0..height {
            let sy0 = f64::from(y) * y_scale;
            let sy1 = f64::from(y + 1) * y_scale;
            let iy0 = (sy0.floor() as u32).min(sh - 1);
            let iy1 = (sy1.ceil() as u32).min(sh);
            for x in 0..width {
                let sx0 = f64::from(x) * x_scale;
                let sx1 = f64::from(x + 1) * x_scale;
                let ix0 = (sx0.floor() as u32).min(sw - 1);
                let ix1 = (sx1.ceil() as u32).min(sw);
                let mut color = [0.0; 3];
                let mut alpha = 0.0;
                let mut weight_sum = 0.0;
                for sy in iy0..iy1 {
                    let wy = (f64::from(sy + 1).min(sy1) - f64::from(sy).max(sy0)).max(0.0);
                    for sx in ix0..ix1 {
                        let wx = (f64::from(sx + 1).min(sx1) - f64::from(sx).max(sx0)).max(0.0);
                        let w = wx * wy;
                        let offset = (sy as usize * sw as usize + sx as usize) * 4;
                        let rgba = &image.rgba()[offset..offset + 4];
                        let weighted_alpha = f64::from(rgba[3]) / 255.0 * w;
                        alpha += weighted_alpha;
                        for channel in 0..3 {
                            color[channel] += f64::from(rgba[channel]) * weighted_alpha;
                        }
                        weight_sum += w;
                    }
                }
                let inv = if weight_sum > 0.0 {
                    1.0 / weight_sum
                } else {
                    1.0
                };
                let avg_alpha = (alpha * inv).clamp(0.0, 1.0);
                let rgb: [u8; 3] = std::array::from_fn(|channel| {
                    (color[channel] * inv + f64::from(background[channel]) * (1.0 - avg_alpha))
                        .round()
                        .clamp(0.0, 255.0) as u8
                });
                let dst_offset = (y as usize * width as usize + x as usize) * 4;
                output[dst_offset..dst_offset + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            }
        }
        Ok(bitmap)
    }

    /// Creates a restrained placeholder that fits the Shell's requested bounds.
    pub fn from_icon(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        Self::from_icon_with_aspect(icon, max_width, max_height, None)
    }

    /// Creates a placeholder sized to match `aspect` (the remote window's real
    /// aspect ratio when known, defaulting to 16:10), preventing Windows 11 DWM
    /// from stretching the real thumbnail into a mismatched placeholder box.
    pub fn from_icon_with_aspect(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        aspect: Option<(u32, u32)>,
    ) -> Result<Self> {
        Self::from_icon_with_background(icon, max_width, max_height, aspect, taskbar_background())
    }

    fn from_icon_with_background(
        icon: &tauri::image::Image<'_>,
        max_width: u32,
        max_height: u32,
        aspect: Option<(u32, u32)>,
        background: [u8; 3],
    ) -> Result<Self> {
        let (width, height) = dimensions_for_aspect(max_width, max_height, aspect)?;
        let icon_width = icon.width() as usize;
        let icon_height = icon.height() as usize;
        let expected_length = icon_width
            .checked_mul(icon_height)
            .and_then(|length| length.checked_mul(4));

        if icon_width == 0 || icon_height == 0 || expected_length != Some(icon.rgba().len()) {
            return Err(Error::new(E_INVALIDARG, "Invalid preview icon dimensions"));
        }

        let (bitmap, bits) = Self::allocate(width, height)?;
        // SAFETY: CreateDIBSection succeeded. At 32 bits per pixel, every row is
        // DWORD aligned without padding, so this is the exact allocation size.
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(bits.cast::<u8>(), width as usize * height as usize * 4)
        };

        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[background[2], background[1], background[0], 255]);
        }

        let scale = (64.0 / icon_width.max(icon_height) as f64)
            .min((width / 2).max(1) as f64 / icon_width as f64)
            .min((height / 2).max(1) as f64 / icon_height as f64)
            .min(1.0);
        let drawn_width = (icon_width as f64 * scale).round().max(1.0) as u32;
        let drawn_height = (icon_height as f64 * scale).round().max(1.0) as u32;
        let left = (width - drawn_width) / 2;
        let top = (height - drawn_height) / 2;

        for y in 0..drawn_height {
            for x in 0..drawn_width {
                let source_x =
                    (f64::from(x) + 0.5) * icon_width as f64 / f64::from(drawn_width) - 0.5;
                let source_y =
                    (f64::from(y) + 0.5) * icon_height as f64 / f64::from(drawn_height) - 0.5;
                let pixel = sample_icon(icon, source_x, source_y, background);
                let offset = (((top + y) * width + left + x) * 4) as usize;
                pixels[offset..offset + 4].copy_from_slice(&pixel);
            }
        }

        Ok(bitmap)
    }

    fn allocate(width: u32, height: u32) -> Result<(Self, *mut u8)> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: both callers provide a bounded, nonempty top-down 32-bit DIB extent.
        let handle = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)? };
        Ok((Self { handle }, bits.cast::<u8>()))
    }

    pub fn handle(&self) -> HBITMAP {
        self.handle
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: this DIB is exclusively owned and never selected into a DC.
        unsafe {
            let _ = DeleteObject(self.handle.into());
        }
    }
}

#[cfg(test)]
fn dimensions(max_width: u32, max_height: u32) -> Result<(u32, u32)> {
    dimensions_for_aspect(max_width, max_height, None)
}

fn dimensions_for_aspect(
    max_width: u32,
    max_height: u32,
    aspect: Option<(u32, u32)>,
) -> Result<(u32, u32)> {
    if max_width == 0 || max_height == 0 {
        return Err(Error::new(E_INVALIDARG, "Preview bounds must be nonzero"));
    }

    let width = max_width.min(1024);
    let height = max_height.min(640);
    let (aw, ah) = aspect.filter(|&(w, h)| w > 0 && h > 0).unwrap_or((16, 10));

    let lhs = u64::from(width) * u64::from(ah);
    let rhs = u64::from(height) * u64::from(aw);
    Ok(if lhs <= rhs {
        let h = ((lhs / u64::from(aw)).max(1) as u32).min(height);
        (width, h)
    } else {
        let w = ((rhs / u64::from(ah)).max(1) as u32).min(width);
        (w, height)
    })
}

/// Interpolates premultiplied colors before compositing onto the opaque canvas,
/// so transparent icon edges do not introduce dark or colored fringes.
fn sample_icon(icon: &tauri::image::Image<'_>, x: f64, y: f64, background: [u8; 3]) -> [u8; 4] {
    let x = x.clamp(0.0, f64::from(icon.width() - 1));
    let y = y.clamp(0.0, f64::from(icon.height() - 1));
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(icon.width() - 1);
    let y1 = (y0 + 1).min(icon.height() - 1);
    let dx = x.fract();
    let dy = y.fract();
    let mut color = [0.0; 3];
    let mut alpha = 0.0;

    for (sx, sy, weight) in [
        (x0, y0, (1.0 - dx) * (1.0 - dy)),
        (x1, y0, dx * (1.0 - dy)),
        (x0, y1, (1.0 - dx) * dy),
        (x1, y1, dx * dy),
    ] {
        let offset = (sy as usize * icon.width() as usize + sx as usize) * 4;
        let rgba = &icon.rgba()[offset..offset + 4];
        let weighted_alpha = f64::from(rgba[3]) / 255.0 * weight;
        alpha += weighted_alpha;

        for channel in 0..3 {
            color[channel] += f64::from(rgba[channel]) * weighted_alpha;
        }
    }

    let rgb: [u8; 3] = std::array::from_fn(|channel| {
        (color[channel] + f64::from(background[channel]) * (1.0 - alpha)).round() as u8
    });

    // The canvas is opaque; its BGRA representation is also premultiplied.
    [rgb[2], rgb[1], rgb[0], 255]
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DIBSECTION, DeleteDC, GetDIBits, GetObjectW,
    };

    #[test]
    fn preview_respects_shell_bounds_and_allocation_limit() {
        for (bounds, expected) in [
            ((320, 200), (320, 200)),
            ((320, 100), (160, 100)),
            ((100, 200), (100, 62)),
            ((u32::MAX, u32::MAX), (1024, 640)),
            ((1, 1), (1, 1)),
            ((1, 200), (1, 1)),
            ((200, 1), (1, 1)),
        ] {
            assert_eq!(dimensions(bounds.0, bounds.1).unwrap(), expected);
        }

        assert!(dimensions(0, 100).is_err());
        assert!(dimensions(100, 0).is_err());
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((1000, 1000))).unwrap(),
            (240, 240)
        );
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((1920, 1080))).unwrap(),
            (400, 225)
        );
        assert_eq!(
            dimensions_for_aspect(400, 240, Some((900, 1600))).unwrap(),
            (135, 240)
        );
    }

    #[test]
    fn transparent_icon_edges_do_not_bleed_color_into_preview() {
        let icon = tauri::image::Image::new_owned(vec![255, 0, 0, 0, 0, 0, 0, 255], 2, 1);

        assert_eq!(
            sample_icon(&icon, 0.0, 0.0, LIGHT_BACKGROUND),
            [252, 250, 248, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.5, 0.0, LIGHT_BACKGROUND),
            [126, 125, 124, 255]
        );
        assert_eq!(
            sample_icon(&icon, 1.0, 0.0, LIGHT_BACKGROUND),
            [0, 0, 0, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.0, 0.0, DARK_BACKGROUND),
            [32, 32, 32, 255]
        );
        assert_eq!(
            sample_icon(&icon, 0.5, 0.0, DARK_BACKGROUND),
            [16, 16, 16, 255]
        );
    }

    #[test]
    fn placeholder_background_follows_light_and_dark_taskbar_themes() {
        assert_eq!(background_for_light_theme(true), LIGHT_BACKGROUND);
        assert_eq!(background_for_light_theme(false), DARK_BACKGROUND);

        let icon = tauri::image::Image::new_owned(vec![20, 40, 60, 255], 1, 1);
        let dark = Bitmap::from_icon_with_background(&icon, 16, 10, None, DARK_BACKGROUND).unwrap();
        let mut dib = DIBSECTION::default();
        // SAFETY: dark owns a live DIB for the readback below.
        unsafe {
            assert_eq!(
                GetObjectW(
                    dark.handle().into(),
                    size_of::<DIBSECTION>() as i32,
                    Some((&mut dib as *mut DIBSECTION).cast()),
                ),
                size_of::<DIBSECTION>() as i32
            );
            let pixels = std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 16 * 10 * 4);
            assert_eq!(&pixels[..4], &[32, 32, 32, 255]);
        }
    }

    #[test]
    fn actual_portrait_thumbnail_fits_shell_bounds_and_preserves_image_pixels() {
        let image = tauri::image::Image::new_owned(
            [[30, 10, 5, 255].repeat(4), [81, 37, 22, 255].repeat(4)].concat(),
            2,
            4,
        );
        for (bound, w, h) in [(100, 2, 4), (2, 1, 2)] {
            let bitmap = Bitmap::from_thumbnail(&image, bound, bound).unwrap();
            let mut dib = DIBSECTION::default();
            // SAFETY: the owning bitmap outlives the metadata query and pixel read.
            unsafe {
                assert_eq!(
                    GetObjectW(
                        bitmap.handle().into(),
                        size_of::<DIBSECTION>() as i32,
                        Some((&mut dib as *mut DIBSECTION).cast())
                    ),
                    size_of::<DIBSECTION>() as i32
                );
                assert_eq!((dib.dsBm.bmWidth, dib.dsBm.bmHeight), (w, h));
                let pixels =
                    std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), (w * h * 4) as usize);
                assert_eq!(&pixels[..4], &[5, 10, 30, 255]);
                assert_eq!(&pixels[pixels.len() - 4..], &[22, 37, 81, 255]);
            }
        }
        assert!(Bitmap::from_thumbnail(&image, 0, 10).is_err());

        let hidpi = tauri::image::Image::new_owned([40, 80, 120, 255].repeat(640 * 360), 640, 360);
        let scaled = Bitmap::from_thumbnail(&hidpi, 200, 150).unwrap();
        let mut dib = DIBSECTION::default();
        // SAFETY: scaled owns its DIB for the metadata and pixel check below.
        unsafe {
            assert_eq!(
                GetObjectW(
                    scaled.handle().into(),
                    size_of::<DIBSECTION>() as i32,
                    Some((&mut dib as *mut DIBSECTION).cast())
                ),
                size_of::<DIBSECTION>() as i32
            );
            assert_eq!((dib.dsBm.bmWidth, dib.dsBm.bmHeight), (200, 113));
            let pixels = std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 200 * 113 * 4);
            assert_eq!(&pixels[..4], &[120, 80, 40, 255]);
        }
    }

    #[test]
    fn native_bitmap_has_top_down_bgra_pixels() {
        let icon = tauri::image::Image::new_owned(vec![20, 40, 60, 255, 70, 90, 110, 255], 1, 2);
        let bitmap =
            Bitmap::from_icon_with_background(&icon, 16, 10, None, LIGHT_BACKGROUND).unwrap();
        let mut dib = DIBSECTION::default();

        // SAFETY: bitmap owns a live DIB; dib is sized for the queried metadata.
        let bytes = unsafe {
            GetObjectW(
                bitmap.handle().into(),
                size_of::<DIBSECTION>() as i32,
                Some((&mut dib as *mut DIBSECTION).cast()),
            )
        };

        assert_eq!(bytes as usize, size_of::<DIBSECTION>());
        assert_eq!(dib.dsBmih.biWidth, 16);
        // GetObject normalizes this height to positive even for a top-down DIB
        // (Microsoft KB186586). Verify orientation through GDI readback below.
        assert_eq!(dib.dsBmih.biHeight, 10);
        assert_eq!(dib.dsBmih.biBitCount, 32);
        // SAFETY: the live bitmap owns 16 × 10 tightly packed 32-bit pixels.
        let pixels =
            unsafe { std::slice::from_raw_parts(dib.dsBm.bmBits.cast::<u8>(), 16 * 10 * 4) };
        assert_eq!(&pixels[..4], &[252, 250, 248, 255]);
        let center = (4 * 16 + 7) * 4;
        assert_eq!(&pixels[center..center + 4], &[60, 40, 20, 255]);

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 16,
                biHeight: -10,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut top_down_pixels = [0u8; 16 * 10 * 4];
        // SAFETY: the private memory DC and live, unselected bitmap stay on this
        // thread. The output buffer exactly fits the requested top-down image.
        let rows = unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let rows = GetDIBits(
                dc,
                bitmap.handle(),
                0,
                10,
                Some(top_down_pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            rows
        };

        assert_eq!(rows, 10);
        // Different upper/lower colors detect inverted storage. GDI's BI_RGB
        // conversion does not promise to preserve the otherwise unused alpha.
        assert_eq!(&top_down_pixels[center..center + 3], &[60, 40, 20]);
        let below = center + 16 * 4;
        assert_eq!(&top_down_pixels[below..below + 3], &[110, 90, 70]);
    }
}
