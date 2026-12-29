//! Crops letterboxed mapped windows out of Windows 11 taskbar thumbnails.
//!
//! Healthy mapped windows (`surface == client`) leave DWM's native live
//! thumbnail untouched. When a mapped window is letterboxed (for example a
//! parked window resized while another mapping is active, or a fixed-size app),
//! Windows 11 ignores `ITaskbarList3::SetThumbnailClip`; enabling DWM's iconic
//! bitmap path only while letterboxed lets us supply a tightly cropped bitmap of
//! the video surface with zero black bars.
use super::{client_extent, current};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT},
        Graphics::{
            Dwm::{
                DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP,
                DwmInvalidateIconicBitmaps, DwmSetIconicLivePreviewBitmap, DwmSetIconicThumbnail,
                DwmSetWindowAttribute,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
                DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, HALFTONE, HBITMAP, HDC, HGDIOBJ,
                SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
            },
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow},
        UI::WindowsAndMessaging::{
            IsIconic, WM_DWMSENDICONICLIVEPREVIEWBITMAP, WM_DWMSENDICONICTHUMBNAIL,
        },
    },
    core::BOOL,
};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const MAX_CAPTURE_DIM: u32 = 8192;

pub(super) fn clip_rect(client: [u32; 2], surface: [u32; 2]) -> Option<[i32; 4]> {
    if client.contains(&0)
        || surface.contains(&0)
        || (surface[0] >= client[0] && surface[1] >= client[1])
    {
        return None;
    }
    Some([
        0,
        0,
        surface[0].min(client[0]) as i32,
        surface[1].min(client[1]) as i32,
    ])
}

pub(super) fn fit_bounds(source: [u32; 2], bounds: [u32; 2]) -> Option<[u32; 2]> {
    if source.contains(&0) || bounds.contains(&0) {
        return None;
    }
    let [sw, sh] = source;
    let [bw, bh] = bounds;
    let scale = (f64::from(bw) / f64::from(sw))
        .min(f64::from(bh) / f64::from(sh))
        .min(1.0);
    let w = (f64::from(sw) * scale).round().max(1.0).min(f64::from(bw)) as u32;
    let h = (f64::from(sh) * scale).round().max(1.0).min(f64::from(bh)) as u32;
    Some([w, h])
}

pub(super) fn sync(hwnd: HWND, client: [u32; 2], surface: [u32; 2]) {
    let clip = clip_rect(client, surface);
    let prev_clip = current().thumbnail_clip.replace(clip);
    let want_iconic = clip.is_some();
    let changed_mode = current().iconic_thumbnail.get() != want_iconic;
    if changed_mode {
        let enabled = BOOL::from(want_iconic);
        // SAFETY: hwnd is a live mapped root owned by this GUI thread.
        unsafe {
            let mut ok = true;
            for attr in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
                if DwmSetWindowAttribute(
                    hwnd,
                    attr,
                    (&enabled as *const BOOL).cast(),
                    std::mem::size_of::<BOOL>() as u32,
                )
                .is_err()
                {
                    ok = false;
                }
            }
            if ok || !want_iconic {
                current().iconic_thumbnail.set(want_iconic);
            }
        }
    }
    if current().iconic_thumbnail.get() && (changed_mode || prev_clip != clip) {
        // SAFETY: hwnd is a live mapped root with iconic bitmaps enabled.
        unsafe {
            let _ = DwmInvalidateIconicBitmaps(hwnd);
        }
    }
}

pub(super) fn invalidate_if_iconic(hwnd: HWND) {
    if current().iconic_thumbnail.get() {
        // SAFETY: hwnd is a live mapped root with iconic bitmaps enabled.
        unsafe {
            let _ = DwmInvalidateIconicBitmaps(hwnd);
        }
    }
}

pub(super) fn handle_message(hwnd: HWND, message: u32, lparam: LPARAM) -> bool {
    if !matches!(
        message,
        WM_DWMSENDICONICTHUMBNAIL | WM_DWMSENDICONICLIVEPREVIEWBITMAP
    ) || !current().mapped_only.get()
        || !current().iconic_thumbnail.get()
    {
        return false;
    }
    let Some(clip) = current().thumbnail_clip.get() else {
        return false;
    };
    // SAFETY: hwnd is live on this GUI thread and no RefCell borrow is held across GDI/DWM calls.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return false;
        }
        let Ok(client) = client_extent(hwnd) else {
            return true;
        };
        let src_w = u32::try_from(clip[2] - clip[0]).unwrap_or(0);
        let src_h = u32::try_from(clip[3] - clip[1]).unwrap_or(0);
        if client.contains(&0)
            || src_w == 0
            || src_h == 0
            || client[0] > MAX_CAPTURE_DIM
            || client[1] > MAX_CAPTURE_DIM
        {
            return true;
        }
        if message == WM_DWMSENDICONICTHUMBNAIL {
            let max_w = ((lparam.0 >> 16) & 0xffff) as u32;
            let max_h = (lparam.0 & 0xffff) as u32;
            if let Some(target) = fit_bounds([src_w, src_h], [max_w, max_h])
                && let Some(dib) = capture_cropped_dib(hwnd, client, clip, target)
            {
                let _ = DwmSetIconicThumbnail(hwnd, dib.bitmap, 0);
            }
        } else if let Some(dib) = capture_cropped_dib(hwnd, client, clip, [src_w, src_h]) {
            let offset = POINT {
                x: clip[0],
                y: clip[1],
            };
            let _ = DwmSetIconicLivePreviewBitmap(hwnd, dib.bitmap, Some(&offset), 0);
        }
    }
    true
}

struct OwnedDc(HDC);
impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this DC was created by CreateCompatibleDC and is unshared.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct OwnedDib {
    bitmap: HBITMAP,
    bits: *mut u8,
    len: usize,
}
impl Drop for OwnedDib {
    fn drop(&mut self) {
        if !self.bitmap.is_invalid() {
            // SAFETY: this DIB is owned exclusively and deselected before drop.
            unsafe {
                let _ = DeleteObject(self.bitmap.into());
            }
        }
    }
}

struct SelectedObject {
    dc: HDC,
    previous: HGDIOBJ,
}
impl Drop for SelectedObject {
    fn drop(&mut self) {
        if !self.previous.is_invalid() {
            // SAFETY: restores the original GDI object before bitmap/DC teardown.
            unsafe {
                let _ = SelectObject(self.dc, self.previous);
            }
        }
    }
}

unsafe fn create_dib(width: u32, height: u32) -> Option<OwnedDib> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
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
    // SAFETY: valid 32-bit top-down BITMAPINFO and non-zero bounded dimensions.
    let bitmap =
        unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if bitmap.is_invalid() || bits.is_null() {
        return None;
    }
    let len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    Some(OwnedDib {
        bitmap,
        bits: bits.cast::<u8>(),
        len,
    })
}

/// Captures `hwnd`'s client area via `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)`,
/// crops strictly to `clip` (removing letterbox bars), and scales to `target`.
unsafe fn capture_cropped_dib(
    hwnd: HWND,
    client: [u32; 2],
    clip: [i32; 4],
    target: [u32; 2],
) -> Option<OwnedDib> {
    // SAFETY: memory DCs and DIBs are owned locally and released via RAII guards.
    unsafe {
        let src_dc = OwnedDc(CreateCompatibleDC(None));
        let dst_dc = OwnedDc(CreateCompatibleDC(None));
        if src_dc.0.is_invalid() || dst_dc.0.is_invalid() {
            return None;
        }
        let src_dib = create_dib(client[0], client[1])?;
        let dst_dib = create_dib(target[0], target[1])?;
        {
            let _src_sel = SelectedObject {
                dc: src_dc.0,
                previous: SelectObject(src_dc.0, src_dib.bitmap.into()),
            };
            let _dst_sel = SelectedObject {
                dc: dst_dc.0,
                previous: SelectObject(dst_dc.0, dst_dib.bitmap.into()),
            };
            if !PrintWindow(
                hwnd,
                src_dc.0,
                PRINT_WINDOW_FLAGS(PW_CLIENTONLY.0 | PW_RENDERFULLCONTENT),
            )
            .as_bool()
            {
                return None;
            }
            let _ = SetStretchBltMode(dst_dc.0, HALFTONE);
            let _ = SetBrushOrgEx(dst_dc.0, 0, 0, None);
            if !StretchBlt(
                dst_dc.0,
                0,
                0,
                target[0] as i32,
                target[1] as i32,
                Some(src_dc.0),
                clip[0],
                clip[1],
                clip[2] - clip[0],
                clip[3] - clip[1],
                SRCCOPY,
            )
            .as_bool()
            {
                return None;
            }
            let _ = GdiFlush();
        }
        // GDI StretchBlt zeroes the alpha byte; DWM requires opaque alpha (0xFF).
        let pixels = std::slice::from_raw_parts_mut(dst_dib.bits, dst_dib.len);
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Some(dst_dib)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_rect_crops_letterboxed_bars_and_clears_on_exact_fit() {
        assert_eq!(
            clip_rect([1918, 1030], [1501, 1030]),
            Some([0, 0, 1501, 1030])
        );
        assert_eq!(clip_rect([958, 1030], [958, 657]), Some([0, 0, 958, 657]));
        assert_eq!(clip_rect([900, 600], [1000, 500]), Some([0, 0, 900, 500]));
        assert_eq!(clip_rect([1918, 1030], [1918, 1030]), None);
        assert_eq!(clip_rect([800, 600], [1000, 800]), None);
        assert_eq!(clip_rect([0, 0], [0, 0]), None);
    }

    #[test]
    fn fit_bounds_preserves_video_aspect_ratio_without_upscaling() {
        // Tall parked surface (215x441) inside 200x120 thumbnail bounds -> narrow portrait thumbnail.
        assert_eq!(fit_bounds([215, 441], [200, 120]), Some([59, 120]));
        // Wide parked surface (464x129) inside 200x120 thumbnail bounds -> wide strip thumbnail.
        assert_eq!(fit_bounds([464, 129], [200, 120]), Some([200, 56]));
        // Smaller than bounds: never upscales.
        assert_eq!(fit_bounds([80, 60], [200, 120]), Some([80, 60]));
        assert_eq!(fit_bounds([0, 60], [200, 120]), None);
    }
}
