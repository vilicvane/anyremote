//! Fallback `PrintWindow(PW_RENDERFULLCONTENT)` capture for live popup/menu/
//! modal-dialog surfaces rejected by Windows 10 WGC (`CreateForWindow`).
//!
//! Only activated when WGC refuses a live visible popup with
//! `ErrorKind::InvalidArgument` (for example owned `#32770` dialogs,
//! `WS_EX_TOOLWINDOW` popups, and `#32768` menus on Windows 10). Windows 11
//! keeps using zero-copy GPU WGC for every surface.

use anyhow::{Context, Result, ensure};
use anyremote_windows_control::WindowSnapshot;
use anyremote_windows_graphics::{Device, Image, PixelFormat};
use std::{
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ,
            MONITOR_DEFAULTTONEAREST, MonitorFromWindow, SelectObject,
        },
    },
    Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    UI::{
        HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongW, IsWindow, IsWindowVisible, WS_EX_LAYERED,
        },
    },
};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
/// Interactive refresh interval (~30 Hz) while a `PrintWindow` fallback menu
/// or modal dialog is open. Identical pixel snapshots are deduplicated before
/// GPU upload so static dialogs consume zero video frames.
const REFRESH_INTERVAL: Duration = Duration::from_millis(33);

struct OwnedDc(HDC);
impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: destroys the private memory DC owned by this guard.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct OwnedBitmap(HBITMAP);
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: destroys the private DIB section owned by this guard.
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

struct SelectedObj(HDC, HGDIOBJ);
impl Drop for SelectedObj {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.1.is_invalid() {
            // SAFETY: restores the prior GDI object before deleting the DIB/DC.
            let _ = unsafe { SelectObject(self.0, self.1) };
        }
    }
}

pub(crate) struct PrintWindowCapture {
    hwnd: HWND,
    device: Arc<Device>,
    last_sample_at: Option<Instant>,
    last_size: [u32; 2],
    last_origin: [i32; 2],
    last_bytes: Vec<u8>,
}

impl PrintWindowCapture {
    pub(crate) fn new(hwnd: HWND, device: Arc<Device>) -> Self {
        Self {
            hwnd,
            device,
            last_sample_at: None,
            last_size: [0, 0],
            last_origin: [0, 0],
            last_bytes: Vec::new(),
        }
    }

    pub(super) fn pending_wait_ms(&self) -> Option<u32> {
        let Some(last) = self.last_sample_at else {
            return Some(1);
        };
        let rem = REFRESH_INTERVAL.saturating_sub(last.elapsed());
        Some(rem.as_millis().clamp(1, u128::from(u32::MAX)) as u32)
    }

    pub(crate) fn capture_now(
        &mut self,
        snapshot: &WindowSnapshot,
        force: bool,
    ) -> Result<Option<(Image, [i32; 2], i64)>> {
        if !force
            && self
                .last_sample_at
                .is_some_and(|last| last.elapsed() < REFRESH_INTERVAL)
        {
            return Ok(None);
        }

        // SAFETY: read-only HWND validity and visibility probes.
        let live =
            unsafe { IsWindow(Some(self.hwnd)).as_bool() && IsWindowVisible(self.hwnd).as_bool() };
        if !live {
            return Err(anyremote_windows_control::Error::Closed.into());
        }

        let win_rect = [
            snapshot.window.left,
            snapshot.window.top,
            snapshot.window.right,
            snapshot.window.bottom,
        ];
        let win_w = u32::try_from(win_rect[2].saturating_sub(win_rect[0])).unwrap_or(0);
        let win_h = u32::try_from(win_rect[3].saturating_sub(win_rect[1])).unwrap_or(0);
        ensure!(
            (1..=crate::compositor::MAX_DIMENSION).contains(&win_w)
                && (1..=crate::compositor::MAX_DIMENSION).contains(&win_h),
            "invalid PrintWindow capture dimensions {}x{}",
            win_w,
            win_h
        );

        let (render_w, render_h) = print_window_render_size(self.hwnd, win_w, win_h);
        let Some(raw_bgra) = capture_window_bgra(self.hwnd, render_w, render_h)? else {
            self.last_sample_at = Some(Instant::now());
            return Ok(None);
        };
        let mut full_bgra = if (render_w, render_h) != (win_w, win_h) {
            scale_bgra_bilinear(&raw_bgra, render_w, render_h, win_w, win_h)
        } else {
            raw_bgra
        };
        // SAFETY: read-only extended style query for layered alpha detection.
        let layered =
            (unsafe { GetWindowLongW(self.hwnd, GWL_EXSTYLE) } as u32) & WS_EX_LAYERED.0 != 0;
        normalize_print_window_alpha(&mut full_bgra, layered);

        let dwm_rect = query_dwm_bounds(self.hwnd);
        let (crop_offset, crop_size, origin) = compute_dwm_crop(win_rect, dwm_rect);
        let pixels = extract_cropped_bgra(&full_bgra, win_w, crop_offset, crop_size);

        self.last_sample_at = Some(Instant::now());
        if !force
            && self.last_size == crop_size
            && self.last_origin == origin
            && self.last_bytes == pixels
        {
            return Ok(None);
        }

        let image = self
            .device
            .upload(PixelFormat::Bgra8, crop_size, &pixels, crop_size[0] * 4)
            .context("upload PrintWindow popup surface")?;
        self.last_size = crop_size;
        self.last_origin = origin;
        self.last_bytes = pixels;
        Ok(Some((image, origin, qpc_timestamp_100ns())))
    }
}

/// DPI-unaware / system-DPI-aware windows on a high-DPI monitor render into
/// `PrintWindow(PW_RENDERFULLCONTENT)` at their logical window DPI rather than
/// the monitor's physical pixel dimensions. Compute the native render extent
/// so the captured bitmap can be scaled up to physical pixels before DWM crop.
fn print_window_render_size(hwnd: HWND, phys_w: u32, phys_h: u32) -> (u32, u32) {
    // SAFETY: read-only window & monitor DPI queries on a live HWND.
    let (win_dpi, mon_dpi) = unsafe {
        let win_dpi = GetDpiForWindow(hwnd);
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mx = 0u32;
        let mut my = 0u32;
        let mon_dpi = if !monitor.0.is_null()
            && GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut mx, &mut my).is_ok()
            && mx > 0
        {
            mx
        } else {
            win_dpi
        };
        (win_dpi, mon_dpi)
    };
    if win_dpi == 0 || mon_dpi == 0 || win_dpi == mon_dpi {
        return (phys_w, phys_h);
    }
    let scaled = |dim: u32| -> u32 {
        let num = u64::from(dim) * u64::from(win_dpi) + u64::from(mon_dpi / 2);
        (num / u64::from(mon_dpi)).clamp(1, u64::from(crate::compositor::MAX_DIMENSION)) as u32
    };
    (scaled(phys_w), scaled(phys_h))
}

fn scale_bgra_bilinear(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let fy = ((dy as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        for dx in 0..dw {
            let fx = ((dx as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;
            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let dst = (dy * dw + dx) * 4;
            for ch in 0..4 {
                let v = f32::from(src[i00 + ch]) * w00
                    + f32::from(src[i10 + ch]) * w10
                    + f32::from(src[i01 + ch]) * w01
                    + f32::from(src[i11 + ch]) * w11;
                out[dst + ch] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

fn capture_window_bgra(hwnd: HWND, width: u32, height: u32) -> Result<Option<Vec<u8>>> {
    // SAFETY: synchronous PrintWindow capture into a private 32bpp DIB section
    // owned by RAII guards for the duration of this call.
    unsafe {
        let dc = OwnedDc(CreateCompatibleDC(None));
        ensure!(!dc.0.is_invalid(), "CreateCompatibleDC failed");

        let bmi = BITMAPINFO {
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
        let bmp = OwnedBitmap(
            CreateDIBSection(Some(dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("CreateDIBSection for PrintWindow")?,
        );
        ensure!(
            !bmp.0.is_invalid() && !bits.is_null(),
            "CreateDIBSection returned null buffer"
        );
        let _sel = SelectedObj(dc.0, SelectObject(dc.0, bmp.0.into()));
        if !PrintWindow(hwnd, dc.0, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                return Err(anyremote_windows_control::Error::Closed.into());
            }
            return Ok(None);
        }
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .context("PrintWindow buffer size overflow")?;
        Ok(Some(
            std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec(),
        ))
    }
}

fn query_dwm_bounds(hwnd: HWND) -> Option<[i32; 4]> {
    let mut bounds = RECT::default();
    // SAFETY: read-only DWM extended-frame bounds query on live HWND.
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    (ok && bounds.right > bounds.left && bounds.bottom > bounds.top).then_some([
        bounds.left,
        bounds.top,
        bounds.right,
        bounds.bottom,
    ])
}

/// Crop `PrintWindow`'s `GetWindowRect` bitmap to `DWMWA_EXTENDED_FRAME_BOUNDS`
/// so invisible DWM resize borders are excluded and the resulting frame extent
/// and origin match `native::capture_origin` pixel-for-pixel.
fn compute_dwm_crop(win: [i32; 4], dwm: Option<[i32; 4]>) -> ([u32; 2], [u32; 2], [i32; 2]) {
    let full_w = (win[2] - win[0]).max(1) as u32;
    let full_h = (win[3] - win[1]).max(1) as u32;
    let Some(bounds) = dwm else {
        return ([0, 0], [full_w, full_h], [win[0], win[1]]);
    };
    let left = bounds[0].clamp(win[0], win[2]);
    let top = bounds[1].clamp(win[1], win[3]);
    let right = bounds[2].clamp(left, win[2]);
    let bottom = bounds[3].clamp(top, win[3]);
    let crop_w = (right - left) as u32;
    let crop_h = (bottom - top) as u32;
    if crop_w == 0 || crop_h == 0 {
        return ([0, 0], [full_w, full_h], [win[0], win[1]]);
    }
    (
        [(left - win[0]) as u32, (top - win[1]) as u32],
        [crop_w, crop_h],
        [left, top],
    )
}

fn extract_cropped_bgra(full: &[u8], full_w: u32, offset: [u32; 2], size: [u32; 2]) -> Vec<u8> {
    if offset == [0, 0] && size[0] == full_w && full.len() == (size[0] * size[1] * 4) as usize {
        return full.to_vec();
    }
    let src_stride = (full_w as usize) * 4;
    let dst_stride = (size[0] as usize) * 4;
    let x_bytes = (offset[0] as usize) * 4;
    let mut out = vec![0u8; dst_stride * (size[1] as usize)];
    for row in 0..(size[1] as usize) {
        let src_start = (offset[1] as usize + row) * src_stride + x_bytes;
        let dst_start = row * dst_stride;
        out[dst_start..dst_start + dst_stride]
            .copy_from_slice(&full[src_start..src_start + dst_stride]);
    }
    out
}

/// Classic Win32 GDI controls inside `#32770` dialogs and `#32768` menus often
/// leave the alpha byte at `0x00` in a 32bpp DIB. Force `alpha = 0xFF` on
/// non-layered opaque windows (and on layered windows where every pixel has
/// `alpha == 0` despite non-zero RGB) so `Compositor` renders them opaquely.
fn normalize_print_window_alpha(bgra: &mut [u8], layered: bool) {
    if !layered {
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        return;
    }
    let mut any_alpha = false;
    let mut any_rgb = false;
    for px in bgra.as_chunks::<4>().0 {
        if px[3] != 0 {
            any_alpha = true;
            break;
        }
        if px[0] != 0 || px[1] != 0 || px[2] != 0 {
            any_rgb = true;
        }
    }
    if !any_alpha && any_rgb {
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
}

fn qpc_timestamp_100ns() -> i64 {
    let mut counter = 0i64;
    let mut freq = 0i64;
    // SAFETY: read-only Win32 performance counter queries.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq <= 0 {
        return 0;
    }
    ((i128::from(counter) * 10_000_000) / i128::from(freq)).min(i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwm_crop_trims_invisible_borders_and_clamps_out_of_bounds_rects() {
        // Typical Win10 dialog with 7px invisible borders on left/right/bottom.
        let (off, sz, orig) = compute_dwm_crop([100, 200, 420, 380], Some([107, 200, 413, 373]));
        assert_eq!(off, [7, 0]);
        assert_eq!(sz, [306, 173]);
        assert_eq!(orig, [107, 200]);

        // DWM rect slightly larger than window rect clamps cleanly.
        let (off2, sz2, orig2) = compute_dwm_crop([100, 200, 200, 300], Some([95, 195, 205, 305]));
        assert_eq!(off2, [0, 0]);
        assert_eq!(sz2, [100, 100]);
        assert_eq!(orig2, [100, 200]);

        // Missing DWM bounds keeps full window rect.
        let (off3, sz3, orig3) = compute_dwm_crop([10, 20, 110, 120], None);
        assert_eq!(off3, [0, 0]);
        assert_eq!(sz3, [100, 100]);
        assert_eq!(orig3, [10, 20]);
    }

    #[test]
    fn print_window_alpha_normalization_fixes_gdi_zero_alpha_and_preserves_layered_alpha() {
        // Opaque GDI dialog with alpha=0 becomes alpha=255.
        let mut opaque = vec![10, 20, 30, 0, 40, 50, 60, 0];
        normalize_print_window_alpha(&mut opaque, false);
        assert_eq!(opaque, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        // Layered window with real per-pixel alpha preserves transparency.
        let mut layered_ok = vec![0, 0, 0, 0, 128, 64, 32, 128];
        normalize_print_window_alpha(&mut layered_ok, true);
        assert_eq!(layered_ok, vec![0, 0, 0, 0, 128, 64, 32, 128]);

        // Layered window where GDI left all alpha bytes zero but drew RGB gets fixed.
        let mut layered_gdi = vec![0, 0, 0, 0, 200, 100, 50, 0];
        normalize_print_window_alpha(&mut layered_gdi, true);
        assert_eq!(layered_gdi, vec![0, 0, 0, 255, 200, 100, 50, 255]);
    }

    #[test]
    fn extract_cropped_bgra_slices_exact_subrect() {
        // 3x2 image, crop [1, 0] size [2, 2].
        let full = vec![
            1, 1, 1, 255, 2, 2, 2, 255, 3, 3, 3, 255, // row 0
            4, 4, 4, 255, 5, 5, 5, 255, 6, 6, 6, 255, // row 1
        ];
        let cropped = extract_cropped_bgra(&full, 3, [1, 0], [2, 2]);
        assert_eq!(
            cropped,
            vec![
                2, 2, 2, 255, 3, 3, 3, 255, // row 0
                5, 5, 5, 255, 6, 6, 6, 255, // row 1
            ]
        );
    }

    #[test]
    #[ignore = "interactive desktop test verifying MediaStream composites owned dialog on Win10/Win11"]
    fn live_media_stream_composites_owned_dialog_over_root_window() {
        use anyremote_session::{Attachment, ViewTarget, WindowRole, media::ViewMapping};
        use anyremote_windows_control::WindowTracker;
        use anyremote_windows_graphics::DevicePolicy;
        use std::sync::mpsc;
        use windows::{
            Win32::{
                Foundation::{COLORREF, HINSTANCE, LPARAM, LRESULT, WPARAM},
                Graphics::Gdi::{
                    BeginPaint, CreateSolidBrush, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
                    UpdateWindow,
                },
                System::Threading::GetCurrentThreadId,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, MSG, MWMO_INPUTAVAILABLE,
                    MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
                    PostThreadMessageW, QS_ALLINPUT, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE,
                    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos,
                    UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_PAINT, WM_QUIT,
                    WNDCLASSW, WS_CAPTION, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
                },
            },
            core::w,
        };

        unsafe extern "system" fn paint(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if msg == WM_PAINT {
                // SAFETY: hwnd belongs to this test process.
                unsafe {
                    let bgr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                    let mut ps = PAINTSTRUCT::default();
                    let dc = BeginPaint(hwnd, &mut ps);
                    let brush = CreateSolidBrush(COLORREF(bgr));
                    FillRect(dc, &ps.rcPaint, brush);
                    let _ = DeleteObject(brush.into());
                    let _ = EndPaint(hwnd, &ps);
                }
                return LRESULT(0);
            }
            // SAFETY: standard DefWindowProcW forwarding.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }

        let (tx, rx) = mpsc::sync_channel::<(usize, usize, u32)>(1);
        let ui = std::thread::spawn(move || {
            // SAFETY: dedicated GUI thread owns test root + owned dialog until WM_QUIT.
            unsafe {
                let cls = w!("AnyRemoteMediaStreamDialogTest");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(paint),
                    lpszClassName: cls,
                    ..Default::default()
                };
                assert_ne!(RegisterClassW(&wc), 0);
                let root = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    cls,
                    w!("Root"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    80,
                    80,
                    480,
                    320,
                    None,
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
                .unwrap();
                SetWindowLongPtrW(root, GWLP_USERDATA, 0x00cc6633);
                let _ = SetWindowPos(
                    root,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(root), None, true);
                let _ = UpdateWindow(root);

                let dialog = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    cls,
                    w!("Save changes?"),
                    WS_POPUP | WS_CAPTION | WS_SYSMENU | WINDOW_STYLE(0x80) | WS_VISIBLE,
                    150,
                    150,
                    260,
                    150,
                    Some(root),
                    None,
                    Some(HINSTANCE::default()),
                    None,
                )
                .unwrap();
                SetWindowLongPtrW(dialog, GWLP_USERDATA, 0x000088ff);
                let _ = SetWindowPos(
                    dialog,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(dialog), None, true);
                let _ = UpdateWindow(dialog);

                tx.send((root.0 as usize, dialog.0 as usize, GetCurrentThreadId()))
                    .unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    if msg.message == WM_APP {
                        let _ = DestroyWindow(dialog);
                        let _ = DestroyWindow(root);
                        break;
                    }
                    DispatchMessageW(&msg);
                }
                let _ = UnregisterClassW(cls, Some(HINSTANCE::default()));
            }
        });

        let (root_raw, dialog_raw, ui_tid) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let result = (|| -> Result<()> {
            let _dpi = crate::native::PhysicalPixels::new().ok();
            let tracker = WindowTracker::new()?;
            let root_target = tracker.track_read_only(HWND(root_raw as *mut _))?;
            let dialog_target = tracker.track_read_only(HWND(dialog_raw as *mut _))?;
            let root_snap = root_target.snapshot()?;
            let dialog_snap = dialog_target.snapshot()?;

            let device = Device::new(DevicePolicy::HardwareOrWarp)?;

            // 1. Directly verify PrintWindowCapture uploads exact orange dialog pixels and deduplicates.
            let mut pw = PrintWindowCapture::new(dialog_target.hwnd(), device.clone());
            let (img, _orig, _ts) = pw
                .capture_now(&dialog_snap, true)?
                .context("expected initial PrintWindow frame")?;
            let bytes = img.readback()?;
            let sz = img.size();
            let off = ((sz[1] / 2) * sz[0] + (sz[0] / 2)) as usize * 4;
            assert_eq!(&bytes[off..off + 4], &[0, 136, 255, 255]);
            assert!(
                pw.capture_now(&dialog_snap, false)?.is_none(),
                "unchanged dialog must not re-upload within refresh interval"
            );

            // 2. Verify full MediaStream + Compositor + EncoderWorker includes BOTH root and owned dialog
            //    (via WGC on Win11, or automatic PrintWindow fallback on Win10 without crashing).
            // SAFETY: initialize test thread message queue before posting wakes.
            let tid = unsafe {
                let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
                GetCurrentThreadId()
            };
            let mut encoder = crate::encoder_worker::EncoderWorker::new_supervised(
                device.clone(),
                device.kind() == anyremote_windows_graphics::DeviceKind::Warp,
                tid,
                WM_APP + 50,
                false,
                |_, _| Ok(()),
            )?;
            let members = vec![
                crate::family::Member {
                    target: dialog_target.clone(),
                    snapshot: dialog_snap.clone(),
                    app_id: 1,
                    app_name: None,
                    app_group_id: None,
                    parent: Some(root_target.id().value()),
                    role: WindowRole::Owned,
                    no_activate: false,
                    click_through: false,
                    transient_popup: false,
                    popup_anchor_remote: None,
                    floating_overlay: false,
                    z_order: 0,
                },
                crate::family::Member {
                    target: root_target.clone(),
                    snapshot: root_snap.clone(),
                    app_id: 1,
                    app_name: None,
                    app_group_id: None,
                    parent: None,
                    role: WindowRole::Independent,
                    no_activate: false,
                    click_through: false,
                    transient_popup: false,
                    popup_anchor_remote: None,
                    floating_overlay: false,
                    z_order: 1,
                },
            ];
            let mut stream = super::super::MediaStream::new(
                Attachment {
                    id: 1,
                    connection_id: 1,
                    target: ViewTarget::Window {
                        app_id: 1,
                        window_id: root_target.id().value(),
                    },
                },
                1,
                &root_target,
                &members,
                device,
                (tid, WM_APP + 50),
                super::super::MediaStreamOptions {
                    diagnostics: false,
                    allow_translation: false,
                    preserve_alpha: false,
                    video_tier: crate::media_ipc::VideoTier::Active,
                },
            )?;

            let deadline = Instant::now() + Duration::from_secs(6);
            let mut saw_both_surfaces = false;
            while Instant::now() < deadline {
                stream.poll(&encoder)?;
                while let Some(comp) = encoder.take(Some(1))? {
                    if let Some((_, frame)) = stream.complete(comp)? {
                        stream.sent(true);
                        if let ViewMapping::Window { surfaces, .. } = &frame.header.mapping {
                            let has_root = surfaces
                                .iter()
                                .any(|s| s.window_id == root_target.id().value());
                            let has_dialog = surfaces
                                .iter()
                                .any(|s| s.window_id == dialog_target.id().value());
                            if has_root && has_dialog {
                                saw_both_surfaces = true;
                                break;
                            }
                        }
                    }
                }
                if saw_both_surfaces {
                    break;
                }
                let wait = stream.pending_wait_ms().unwrap_or(50).min(50);
                // SAFETY: pumps messages on this test thread only.
                unsafe {
                    let _ =
                        MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
            }
            drop(stream);
            let _ = encoder.shutdown();
            ensure!(
                saw_both_surfaces,
                "MediaStream never produced a composed frame containing both root and owned dialog"
            );
            Ok(())
        })();

        // SAFETY: tear down GUI thread cleanly.
        unsafe {
            let _ = PostThreadMessageW(ui_tid, WM_APP, WPARAM(0), LPARAM(0));
            let _ = PostThreadMessageW(ui_tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = ui.join();
        result.unwrap();
    }
}
