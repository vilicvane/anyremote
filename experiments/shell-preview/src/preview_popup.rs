//! A nonactivating local flyout showing the remote Shell's original premultiplied pixels.

use std::{ffi::c_void, mem::size_of};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::w,
};

use crate::{Surface, Update};

struct MemoryDc(HDC);

impl Drop for MemoryDc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

struct Dib {
    dc: MemoryDc,
    _bitmap: Bitmap,
    previous: HGDIOBJ,
    pixels: *mut u8,
    size: [u32; 2],
}

impl Dib {
    fn new(size: [u32; 2]) -> Result<Self> {
        unsafe {
            let dc = MemoryDc(CreateCompatibleDC(None));
            ensure!(!dc.0.is_invalid(), "create flyout memory DC");
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size[0] as i32,
                    biHeight: -(size[1] as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = std::ptr::null_mut();
            let bitmap = Bitmap(CreateDIBSection(
                Some(dc.0),
                &info,
                DIB_RGB_COLORS,
                &mut pixels,
                None,
                0,
            )?);
            ensure!(!pixels.is_null(), "flyout DIB has no pixels");
            let previous = SelectObject(dc.0, bitmap.0.into());
            ensure!(!previous.is_invalid(), "select flyout bitmap");
            Ok(Self {
                dc,
                _bitmap: bitmap,
                previous,
                pixels: pixels.cast(),
                size,
            })
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        // The selected top-down 32-bit DIB has no row padding beyond width * 4.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            )
        }
    }

    fn pixels(&self) -> &[u8] {
        // The allocation and stride are the same as in pixels_mut.
        unsafe {
            std::slice::from_raw_parts(
                self.pixels,
                self.size[0] as usize * self.size[1] as usize * 4,
            )
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // Deselect before either owned GDI resource is destroyed.
        unsafe {
            SelectObject(self.dc.0, self.previous);
        }
    }
}

/// Local decoration, not an image of the remote desktop's shadow or backdrop.
/// A separate, input-transparent sibling leaves the preview's coordinates intact.
struct Shadow {
    window: HWND,
    instance: HINSTANCE,
    bitmap: Option<Dib>,
    mask: Vec<u8>,
    size: [u32; 2],
    radius: usize,
    visible: bool,
}

impl Shadow {
    fn new(owner: HWND, instance: HINSTANCE) -> Result<Self> {
        unsafe {
            let class = WNDCLASSW {
                hInstance: instance,
                lpfnWndProc: Some(shadow_proc),
                lpszClassName: w!("AnyRemoteShellVideoShadow"),
                ..Default::default()
            };
            ensure!(RegisterClassW(&class) != 0, "register flyout shadow class");
            let window = match CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST,
                class.lpszClassName,
                w!("AnyRemote local preview shadow"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance),
                None,
            ) {
                Ok(window) => window,
                Err(error) => {
                    let _ = UnregisterClassW(class.lpszClassName, Some(instance));
                    return Err(error.into());
                }
            };
            Ok(Self {
                window,
                instance,
                bitmap: None,
                mask: Vec::new(),
                size: [0, 0],
                radius: 0,
                visible: false,
            })
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
        }
    }

    fn show(&mut self, preview: HWND, content: RECT, bitmap: &Dib, dpi: u32) -> Result<()> {
        // Three separable box blurs approximate a Gaussian. Cache the shape:
        // changes to thumbnail colors alone must not rerun the blur.
        let radius = (f64::from(dpi.max(96)) / 96.0 * 6.0).round() as usize;
        let offset = (f64::from(dpi.max(96)) / 96.0 * 4.0).round() as i32;
        let changed = self.size != bitmap.size
            || self.radius != radius
            || !same_alpha(&self.mask, bitmap.pixels());
        let padding = shadow_padding(radius) as i32;
        let destination = POINT {
            x: content.left - padding,
            y: content.top - padding + offset,
        };
        if changed {
            let mask: Vec<_> = bitmap
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3])
                .collect();
            let (size, pixels) = shadow_pixels(&mask, bitmap.size, radius)?;
            if self.bitmap.as_ref().is_none_or(|dib| dib.size != size) {
                self.bitmap = Some(Dib::new(size)?);
            }
            let shadow = self.bitmap.as_mut().unwrap();
            shadow.pixels_mut().copy_from_slice(&pixels);
            present(self.window, shadow, destination)?;
            self.mask = mask;
            self.size = bitmap.size;
            self.radius = radius;
        }
        // Owned windows must remain above their owner, so the shadow and preview
        // share the APP owner instead of making the shadow owned by the preview.
        // Place the shadow immediately below the preview without activation.
        unsafe {
            SetWindowPos(
                self.window,
                Some(preview),
                destination.x,
                destination.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
        }
        self.visible = true;
        Ok(())
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
            let _ = UnregisterClassW(w!("AnyRemoteShellVideoShadow"), Some(self.instance));
        }
    }
}

unsafe extern "system" fn shadow_proc(
    window: HWND,
    message: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(window, message, wp, lp) },
    }
}

fn present(window: HWND, bitmap: &Dib, destination: POINT) -> Result<()> {
    unsafe {
        UpdateLayeredWindow(
            window,
            None,
            Some(&destination),
            Some(&SIZE {
                cx: bitmap.size[0] as i32,
                cy: bitmap.size[1] as i32,
            }),
            Some(bitmap.dc.0),
            Some(&POINT::default()),
            COLORREF(0),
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

fn shadow_padding(radius: usize) -> usize {
    // Each pass expands support by radius. Keep an additional transparent row
    // so the outermost layered-window pixel cannot clip a nonzero alpha value.
    radius * 3 + 1
}

fn same_alpha(mask: &[u8], pixels: &[u8]) -> bool {
    mask.len() == pixels.len() / 4
        && mask
            .iter()
            .zip(pixels.as_chunks::<4>().0.iter())
            .all(|(a, p)| *a == p[3])
}

fn shadow_pixels(mask: &[u8], size: [u32; 2], radius: usize) -> Result<([u32; 2], Vec<u8>)> {
    ensure!(radius > 0 && radius <= 96, "invalid shadow blur radius");
    ensure!(
        mask.len() == size[0] as usize * size[1] as usize,
        "invalid shadow mask"
    );
    let padding = shadow_padding(radius);
    let width = size[0] as usize + padding * 2;
    let height = size[1] as usize + padding * 2;
    let length = width.checked_mul(height).context("shadow size overflow")?;
    ensure!(
        length <= 16 * 1024 * 1024,
        "shadow exceeds presentation bound"
    );
    let mut blurred = vec![0_u8; length];
    for y in 0..size[1] as usize {
        let start = (y + padding) * width + padding;
        let from = y * size[0] as usize;
        blurred[start..start + size[0] as usize]
            .copy_from_slice(&mask[from..from + size[0] as usize]);
    }
    let mut scratch = vec![0_u8; length];
    for _ in 0..3 {
        box_blur(&blurred, &mut scratch, width, height, radius, true);
        box_blur(&scratch, &mut blurred, width, height, radius, false);
    }
    let mut pixels = vec![0_u8; length * 4];
    for (pixel, coverage) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(blurred) {
        // A neutral black local shadow, with at most 25% opacity. RGB remains
        // zero, hence valid premultiplied data at every fractional alpha value.
        pixel[3] = ((u16::from(coverage) * 64 + 127) / 255) as u8;
    }
    Ok(([width as u32, height as u32], pixels))
}

fn box_blur(
    source: &[u8],
    output: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    horizontal: bool,
) {
    let (lines, length, step, line_step) = if horizontal {
        (height, width, 1, width)
    } else {
        (width, height, width, 1)
    };
    let divisor = (radius * 2 + 1) as u32;
    for line in 0..lines {
        let start = line * line_step;
        let mut sum: u32 = (0..=radius.min(length - 1))
            .map(|i| u32::from(source[start + i * step]))
            .sum();
        for at in 0..length {
            output[start + at * step] = ((sum + divisor / 2) / divisor) as u8;
            if at >= radius {
                sum -= u32::from(source[start + (at - radius) * step]);
            }
            if at + radius + 1 < length {
                sum += u32::from(source[start + (at + radius + 1) * step]);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct FrameKey {
    timestamp: i64,
    surface: Surface,
    source: [u32; 2],
    displayed: [u32; 2],
}

/// Owned, thread-bound layered popup. The caller's WndProc handles input and focus.
/// The owner, callback and `state_ptr` must remain valid until this object is dropped.
pub struct PreviewPopup {
    window: HWND,
    instance: HINSTANCE,
    bitmap: Option<Dib>,
    frame: Option<FrameKey>,
    shadow: Shadow,
    visible: bool,
}

impl PreviewPopup {
    pub fn new(owner: HWND, state_ptr: *mut c_void, wndproc: WNDPROC) -> Result<Self> {
        unsafe {
            ensure!(
                IsWindow(Some(owner)).as_bool(),
                "flyout owner is not a window"
            );
            ensure!(wndproc.is_some(), "flyout requires a window procedure");
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let shadow = Shadow::new(owner, instance)?;
            let class = WNDCLASSW {
                hInstance: instance,
                lpfnWndProc: wndproc,
                lpszClassName: w!("AnyRemoteShellVideoFlyout"),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            ensure!(RegisterClassW(&class) != 0, "register flyout class");
            let window = match CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                class.lpszClassName,
                w!("AnyRemote remote Shell preview"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance),
                Some(state_ptr.cast_const()),
            ) {
                Ok(window) => window,
                Err(error) => {
                    let _ = UnregisterClassW(class.lpszClassName, Some(instance));
                    return Err(error.into());
                }
            };
            Ok(Self {
                window,
                instance,
                bitmap: None,
                frame: None,
                shadow,
                visible: false,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.window
    }

    pub fn hide(&mut self) {
        self.shadow.hide();
        if self.visible {
            // Clear before ShowWindow, which can reenter the caller's procedure.
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
        }
    }

    /// Positions the flyout above the local taskbar button in physical screen pixels.
    /// `scale` is supplied by the owner; an empty update hides the popup and returns an empty rect.
    pub fn show(&mut self, update: &Update, button: RECT, scale: f64) -> Result<RECT> {
        let Some(surface) = update.surface.as_ref() else {
            self.hide();
            return Ok(RECT::default());
        };
        if update.width == 0 || update.height == 0 || update.bgra.is_empty() {
            self.hide();
            return Ok(RECT::default());
        }
        let expected = u64::from(update.width)
            .checked_mul(u64::from(update.height))
            .and_then(|pixels| pixels.checked_mul(4))
            .context("flyout pixel length overflow")?;
        ensure!(
            expected <= 64 * 1024 * 1024 && update.bgra.len() as u64 == expected,
            "invalid flyout pixel length"
        );
        let center = POINT {
            x: ((i64::from(button.left) + i64::from(button.right)) / 2) as i32,
            y: ((i64::from(button.top) + i64::from(button.bottom)) / 2) as i32,
        };
        let monitor = unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            unsafe { GetMonitorInfoW(monitor, &mut info).as_bool() },
            "flyout monitor bounds unavailable"
        );
        let placement = popup_rect([update.width, update.height], button, info.rcWork, scale)?;
        let displayed = [
            (placement.right - placement.left) as u32,
            (placement.bottom - placement.top) as u32,
        ];
        let key = FrameKey {
            timestamp: update.capture_timestamp_100ns,
            surface: surface.clone(),
            source: [update.width, update.height],
            displayed,
        };
        if self.bitmap.as_ref().is_none_or(|dib| dib.size != displayed) {
            self.bitmap = Some(Dib::new(displayed)?);
            self.frame = None;
        }
        let bitmap = self.bitmap.as_mut().unwrap();
        if self.frame.as_ref() != Some(&key) {
            scale_premultiplied(&update.bgra, key.source, displayed, bitmap.pixels_mut());
            self.frame = Some(key);
        }
        let destination = POINT {
            x: placement.left,
            y: placement.top,
        };
        present(self.window, bitmap, destination)?;
        unsafe {
            if !self.visible {
                self.visible = true;
                let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
            }
        }
        self.shadow.show(self.window, placement, bitmap, unsafe {
            GetDpiForWindow(self.window)
        })?;
        Ok(placement)
    }
}

impl Drop for PreviewPopup {
    fn drop(&mut self) {
        self.shadow.hide();
        unsafe {
            if IsWindow(Some(self.window)).as_bool() {
                let _ = DestroyWindow(self.window);
            }
            let _ = UnregisterClassW(w!("AnyRemoteShellVideoFlyout"), Some(self.instance));
        }
    }
}

fn popup_rect(source: [u32; 2], button: RECT, work: RECT, scale: f64) -> Result<RECT> {
    ensure!(
        source[0] > 0 && source[1] > 0 && scale.is_finite() && scale > 0.0,
        "invalid flyout scale or size"
    );
    let work_width = i64::from(work.right) - i64::from(work.left);
    let work_height = i64::from(work.bottom) - i64::from(work.top);
    ensure!(work_width > 0 && work_height > 0, "empty monitor work area");
    let padding = (8.0 * scale).round().clamp(0.0, work_height as f64) as i64;
    let bottom =
        (i64::from(button.top) - padding).clamp(i64::from(work.top) + 1, i64::from(work.bottom));
    let available_height = bottom - i64::from(work.top);
    let fitted = scale
        .min(work_width as f64 / f64::from(source[0]))
        .min(available_height as f64 / f64::from(source[1]));
    let width = (f64::from(source[0]) * fitted)
        .round()
        .clamp(1.0, work_width as f64) as i64;
    let height = (f64::from(source[1]) * fitted)
        .round()
        .clamp(1.0, available_height as f64) as i64;
    let center = (i64::from(button.left) + i64::from(button.right)) / 2;
    let left = (center - width / 2).clamp(i64::from(work.left), i64::from(work.right) - width);
    Ok(RECT {
        left: left as i32,
        top: (bottom - height) as i32,
        right: (left + width) as i32,
        bottom: bottom as i32,
    })
}

fn scale_premultiplied(source: &[u8], original: [u32; 2], displayed: [u32; 2], output: &mut [u8]) {
    if original == displayed {
        output.copy_from_slice(source);
        return;
    }
    // Interpolate color and alpha together in their existing premultiplied space.
    // Multiplying RGB by alpha again would darken antialiased edges and shadows.
    let columns: Vec<_> = (0..displayed[0])
        .map(|x| {
            let at = ((f64::from(x) + 0.5) * f64::from(original[0]) / f64::from(displayed[0])
                - 0.5)
                .clamp(0.0, f64::from(original[0] - 1));
            let first = at.floor() as usize;
            (
                first,
                (first + 1).min(original[0] as usize - 1),
                at - first as f64,
            )
        })
        .collect();
    for y in 0..displayed[1] as usize {
        let at = ((y as f64 + 0.5) * f64::from(original[1]) / f64::from(displayed[1]) - 0.5)
            .clamp(0.0, f64::from(original[1] - 1));
        let top = at.floor() as usize;
        let bottom = (top + 1).min(original[1] as usize - 1);
        let vertical = at - top as f64;
        for (x, &(left, right, horizontal)) in columns.iter().enumerate() {
            for channel in 0..4 {
                let index = |row, column| (row * original[0] as usize + column) * 4 + channel;
                let a = f64::from(source[index(top, left)]);
                let b = f64::from(source[index(top, right)]);
                let c = f64::from(source[index(bottom, left)]);
                let d = f64::from(source[index(bottom, right)]);
                let upper = a + (b - a) * horizontal;
                let lower = c + (d - c) * horizontal;
                output[(y * displayed[0] as usize + x) * 4 + channel] =
                    (upper + (lower - upper) * vertical).round() as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_uses_negative_monitor_coordinates_and_stable_bottom() -> Result<()> {
        let work = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let button = RECT {
            left: -970,
            top: 1040,
            right: -910,
            bottom: 1080,
        };
        let first = popup_rect([600, 180], button, work, 2.0)?;
        assert_eq!(
            [first.left, first.top, first.right, first.bottom],
            [-1540, 664, -340, 1024]
        );
        let smaller = popup_rect([300, 120], button, work, 2.0)?;
        assert_eq!(smaller.bottom, first.bottom);
        let large = popup_rect([4000, 3000], button, work, 2.0)?;
        assert!(
            large.left >= work.left
                && large.right <= work.right
                && large.top >= work.top
                && large.bottom <= work.bottom
        );
        Ok(())
    }

    #[test]
    fn scaling_preserves_premultiplied_transparency() {
        let source = [0, 0, 128, 128, 0, 0, 0, 0];
        let mut output = [0; 12];
        scale_premultiplied(&source, [2, 1], [3, 1], &mut output);
        assert_eq!(output, [0, 0, 128, 128, 0, 0, 64, 64, 0, 0, 0, 0]);
        let mut original = [0; 8];
        scale_premultiplied(&source, [2, 1], [2, 1], &mut original);
        assert_eq!(original, source);
    }

    #[test]
    fn shadow_follows_alpha_and_keeps_transparent_padding() -> Result<()> {
        let radius = 2;
        let padding = shadow_padding(radius);
        let mut mask = vec![0; 40 * 40];
        // A bounded silhouette, rather than an opaque rectangular window.
        for y in 10..30 {
            mask[y * 40 + 10..y * 40 + 30].fill(255);
        }
        let (size, pixels) = shadow_pixels(&mask, [40, 40], radius)?;
        let alpha = |x: usize, y: usize| pixels[(y * size[0] as usize + x) * 4 + 3];
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[..3] == [0; 3] && p[3] <= 64)
        );
        for x in 0..size[0] as usize {
            assert_eq!(alpha(x, 0), 0);
            assert_eq!(alpha(x, size[1] as usize - 1), 0);
        }
        for y in 0..size[1] as usize {
            assert_eq!(alpha(0, y), 0);
            assert_eq!(alpha(size[0] as usize - 1, y), 0);
        }
        assert_eq!(alpha(padding, padding), 0);
        assert_eq!(alpha(padding + 20, padding + 20), 64);
        let feather: Vec<_> = (3..=20).map(|x| alpha(padding + x, padding + 20)).collect();
        assert!(feather.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(feather.iter().any(|a| (1..64).contains(a)));
        assert_eq!(mask[0], 0);
        assert_eq!(mask[20 * 40 + 20], 255);
        let (_, empty) = shadow_pixels(&vec![0; 40 * 40], [40, 40], radius)?;
        assert!(empty.iter().all(|value| *value == 0));
        Ok(())
    }

    #[test]
    fn changing_video_colors_reuses_the_same_shadow_shape() {
        let mask = [0, 128, 255];
        assert!(same_alpha(
            &mask,
            &[0, 0, 0, 0, 64, 64, 64, 128, 255, 0, 0, 255]
        ));
        assert!(same_alpha(
            &mask,
            &[0, 0, 0, 0, 0, 128, 0, 128, 0, 255, 0, 255]
        ));
        assert!(!same_alpha(
            &mask,
            &[0, 0, 0, 0, 0, 0, 0, 127, 0, 0, 0, 255]
        ));
        assert!(!same_alpha(&mask, &[0; 8]));
    }
}
