//! A nonactivating local flyout showing the remote Shell's original premultiplied pixels.

use std::{ffi::c_void, mem::size_of};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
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
}

impl Drop for Dib {
    fn drop(&mut self) {
        // Deselect before either owned GDI resource is destroyed.
        unsafe {
            SelectObject(self.dc.0, self.previous);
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
                visible: false,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.window
    }

    pub fn hide(&mut self) {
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
        let size = SIZE {
            cx: displayed[0] as i32,
            cy: displayed[1] as i32,
        };
        let source = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                self.window,
                None,
                Some(&destination),
                Some(&size),
                Some(bitmap.dc.0),
                Some(&source),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
            if !self.visible {
                self.visible = true;
                let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
            }
        }
        Ok(placement)
    }
}

impl Drop for PreviewPopup {
    fn drop(&mut self) {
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
}
