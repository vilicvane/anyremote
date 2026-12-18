//! Icon pixels for an already-authorized native window lifetime.
//!
//! Run on the catalog worker, never its actor or the target's UI thread. Message
//! queries share one budget; file/resource extraction also stays off the actor.

use anyhow::{Context, Result, ensure};
use anyremote_windows_control::TrackedWindow;
use std::{
    mem::size_of,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, SIZE},
        Graphics::Gdi::*,
        System::Threading::{
            GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::{
            Shell::{
                FOLDERID_AppsFolder, IShellItemImageFactory, KF_FLAG_DONT_VERIFY,
                SHCreateItemFromParsingName, SHCreateItemInKnownFolder, SHDefExtractIconW,
                SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, PWSTR},
};

const MESSAGE_BUDGET: Duration = Duration::from_millis(150);
const MAX_EDGE: u32 = 256;

mod executable;
pub(crate) use executable::read_executable;

pub(crate) struct Icon {
    pub width: u32,
    pub height: u32,
    /// Straight (not premultiplied), top-down RGBA8 at the requested physical size.
    pub rgba: Vec<u8>,
}

pub(crate) fn read(target: &TrackedWindow, edge: u32) -> Result<Option<Icon>> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "icon edge outside supported range"
    );
    target.validate()?;
    let snapshot = target.snapshot()?;
    // SendMessageTimeout does not enforce its timeout for the calling queue.
    // The catalog worker never attaches its input queue to another UI thread.
    // SAFETY: reads only this worker's native thread ID.
    let current_thread = unsafe { GetCurrentThreadId() };
    ensure!(
        current_thread != snapshot.thread_id,
        "icon query requires a separate worker thread"
    );
    let deadline = Instant::now() + MESSAGE_BUDGET;
    let mut owned = None;
    for kind in [ICON_BIG, ICON_SMALL, ICON_SMALL2] {
        target.validate()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut result = 0;
        // SAFETY: Strong native lifetime validated above; WM_GETICON has no
        // borrowed pointer payload. No NOTIMEOUTIFNOTHUNG exemption is used.
        let sent = unsafe {
            SendMessageTimeoutW(
                target.hwnd(),
                WM_GETICON,
                windows::Win32::Foundation::WPARAM(kind as usize),
                windows::Win32::Foundation::LPARAM(snapshot.dpi as isize),
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT | SMTO_BLOCK,
                remaining.as_millis().max(1) as u32,
                Some(&mut result),
            )
        };
        target.validate()?;
        if sent.0 == 0 {
            break;
        }
        owned = copy_borrowed(result);
        if owned.is_some() {
            break;
        }
    }
    if owned.is_none() {
        for index in [GCLP_HICON, GCLP_HICONSM] {
            target.validate()?;
            // SAFETY: These indexes read borrowed icon handles, not APP memory.
            owned = copy_borrowed(unsafe { GetClassLongPtrW(target.hwnd(), index) });
            target.validate()?;
            if owned.is_some() {
                break;
            }
        }
    }
    if owned.is_none() {
        let effective_pid = crate::app_identity::hosted_uwp_pid(target.hwnd(), snapshot.pid);
        owned = process_icon(target, effective_pid, edge)?;
        if owned.is_none()
            && let Some(icon) = packaged_process_icon(target, effective_pid, edge)?
        {
            target.validate()?;
            return Ok(Some(icon));
        }
    }
    let pixels = owned
        .map(|icon| rasterize(&icon, edge))
        .transpose()?
        .flatten();
    // A late answer from an old/replaced HWND is never a publishable icon.
    target.validate()?;
    Ok(pixels)
}

pub(crate) fn read_apps_folder_icon(aumid: &str, edge: u32) -> Result<Option<Icon>> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "icon edge outside supported range"
    );
    if !crate::app_identity::is_packaged_aumid(aumid) {
        return Ok(None);
    }

    let wide: Vec<u16> = aumid.encode_utf16().chain(Some(0)).collect();

    // SAFETY: read-only Shell image factory lookup in FOLDERID_AppsFolder.
    let Ok(factory) = (unsafe {
        SHCreateItemInKnownFolder::<_, IShellItemImageFactory>(
            &FOLDERID_AppsFolder,
            KF_FLAG_DONT_VERIFY,
            PCWSTR(wide.as_ptr()),
        )
    }) else {
        return Ok(None);
    };

    shell_factory_icon(&factory, edge)
}

pub(crate) fn read_shell_file_icon_wide(wide_path: &[u16], edge: u32) -> Result<Option<Icon>> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "icon edge outside supported range"
    );
    if wide_path.is_empty() {
        return Ok(None);
    }

    // SAFETY: wide_path is a NUL-terminated path pinned by local_executable::Image.
    let Ok(factory) = (unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(
            PCWSTR(wide_path.as_ptr()),
            None,
        )
    }) else {
        return Ok(None);
    };

    shell_factory_icon(&factory, edge)
}

fn shell_factory_icon(factory: &IShellItemImageFactory, edge: u32) -> Result<Option<Icon>> {
    // SAFETY: requests an icon-only DIB scaled to fit edge x edge; returned HBITMAP is owned by Bitmap.
    let Ok(raw_bitmap) = (unsafe {
        factory.GetImage(
            SIZE {
                cx: edge as i32,
                cy: edge as i32,
            },
            SIIGBF_ICONONLY,
        )
    }) else {
        return Ok(None);
    };
    if raw_bitmap.is_invalid() {
        return Ok(None);
    }

    let bitmap = Bitmap(raw_bitmap);
    let plane = plane(bitmap.0)?;
    let width = plane.width as u32;
    let height = plane.height as u32;
    if width == 0 || height == 0 || width > MAX_EDGE * 4 || height > MAX_EDGE * 4 {
        return Ok(None);
    }

    let pixels = plane.bgra.as_chunks::<4>().0;
    let all_zero_alpha = pixels.iter().all(|px| px[3] == 0);
    let any_rgb = pixels
        .iter()
        .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0);
    if all_zero_alpha && !any_rgb {
        return Ok(None);
    }

    let mut rgba = vec![0u8; (edge * edge * 4) as usize];
    if width <= edge && height <= edge {
        let offset_x = ((edge - width) / 2) as usize;
        let offset_y = ((edge - height) / 2) as usize;

        for (y, row) in plane.bgra.chunks_exact(plane.width * 4).enumerate() {
            let dst_row_start = ((offset_y + y) * (edge as usize) + offset_x) * 4;
            for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
                let alpha = if all_zero_alpha { 255 } else { px[3] };
                let dst = dst_row_start + x * 4;
                rgba[dst..dst + 4].copy_from_slice(&[px[2], px[1], px[0], alpha]);
            }
        }
    } else {
        let max_dim = width.max(height);
        let dst_w = ((width * edge + max_dim / 2) / max_dim).clamp(1, edge);
        let dst_h = ((height * edge + max_dim / 2) / max_dim).clamp(1, edge);
        let offset_x = ((edge - dst_w) / 2) as usize;
        let offset_y = ((edge - dst_h) / 2) as usize;

        for dy in 0..dst_h as usize {
            let sy = ((dy * plane.height) / dst_h as usize).min(plane.height - 1);
            let dst_row_start = ((offset_y + dy) * (edge as usize) + offset_x) * 4;
            for dx in 0..dst_w as usize {
                let sx = ((dx * plane.width) / dst_w as usize).min(plane.width - 1);
                let px = pixels[sy * plane.width + sx];
                let alpha = if all_zero_alpha { 255 } else { px[3] };
                let dst = dst_row_start + dx * 4;
                rgba[dst..dst + 4].copy_from_slice(&[px[2], px[1], px[0], alpha]);
            }
        }
    }

    Ok(Some(Icon {
        width: edge,
        height: edge,
        rgba,
    }))
}

fn packaged_process_icon(target: &TrackedWindow, pid: u32, edge: u32) -> Result<Option<Icon>> {
    target.validate()?;

    // SAFETY: query-limited handle to read package AppUserModelId for the live window's process.
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return Ok(None);
    };
    let process = Process(process);
    target.validate()?;

    let Some(aumid) = crate::app_identity::process_aumid(process.0) else {
        return Ok(None);
    };
    read_apps_folder_icon(&aumid, edge)
}

fn copy_borrowed(value: usize) -> Option<OwnedIcon> {
    if value == 0 {
        return None;
    }
    // SAFETY: USER owns the source. CopyIcon either copies its current content
    // or fails if the APP removed it; only the independent copy is destroyed.
    unsafe { CopyIcon(HICON(value as *mut _)).ok().map(OwnedIcon) }
}

fn process_icon(target: &TrackedWindow, pid: u32, edge: u32) -> Result<Option<OwnedIcon>> {
    target.validate()?;
    // SAFETY: the target lease retains the original process and rejects PID
    // reuse; this new handle requests only process query access.
    let process = Process(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .context("open authorized icon process")?,
    );
    target.validate()?;
    let mut path = vec![0u16; 32768];
    let mut length = (path.len() - 1) as u32;
    // SAFETY: process is retained and path/length describe writable storage.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
    }
    .context("read authorized icon process image")?;
    target.validate()?;
    ensure!(
        length > 0 && (length as usize) < path.len(),
        "invalid process image path"
    );
    path[length as usize] = 0;
    let owned = extract_file(&path, edge);
    target.validate()?;
    Ok(owned)
}

fn extract_file(path: &[u16], edge: u32) -> Option<OwnedIcon> {
    let mut icon = HICON::default();
    // SAFETY: default PE/icon extraction receives a terminated path from the
    // authorized source, without executing the image or a shell extension.
    let result =
        unsafe { SHDefExtractIconW(PCWSTR(path.as_ptr()), 0, 0, Some(&mut icon), None, edge) };
    let owned = (!icon.is_invalid()).then_some(OwnedIcon(icon));
    // Missing/unreadable executable resources are an unavailable fallback.
    if result.is_ok() { owned } else { None }
}

struct Process(HANDLE);
impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns the handle from OpenProcess.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
struct OwnedIcon(HICON);
impl Drop for OwnedIcon {
    fn drop(&mut self) {
        // SAFETY: only CopyIcon/extraction outputs enter this owned wrapper.
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}
struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: owned GetIconInfo/DIB bitmap is no longer selected in a DC.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}
struct Dc(HDC);
impl Drop for Dc {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns a private memory DC.
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Plane {
    width: usize,
    height: usize,
    bgra: Vec<u8>,
}

fn plane(bitmap: HBITMAP) -> Result<Plane> {
    let mut object = BITMAP::default();
    // SAFETY: GetIconInfo created this owned bitmap. Outputs are sized and the
    // bitmap is not selected into any DC during GetDIBits.
    unsafe {
        ensure!(
            GetObjectW(
                bitmap.into(),
                size_of::<BITMAP>() as _,
                Some((&mut object as *mut BITMAP).cast())
            ) > 0,
            "read icon bitmap geometry"
        );
        ensure!(
            (1..=512).contains(&object.bmWidth) && (1..=1024).contains(&object.bmHeight),
            "icon bitmap exceeds bounds"
        );
        let mut info = bitmap_info(object.bmWidth, object.bmHeight);
        let mut bgra = vec![0; (object.bmWidth * object.bmHeight * 4) as usize];
        let dc = Dc(CreateCompatibleDC(None));
        ensure!(!dc.0.is_invalid(), "create icon bitmap DC");
        let rows = GetDIBits(
            dc.0,
            bitmap,
            0,
            object.bmHeight as _,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ensure!(rows == object.bmHeight, "read icon bitmap pixels");
        Ok(Plane {
            width: object.bmWidth as usize,
            height: object.bmHeight as usize,
            bgra,
        })
    }
}

/// Read the native cursor planes without scaling, losing destination-dependent
/// inversion, or assuming that applications use a standard cursor resource.
pub(crate) fn cursor_planes(
    cursor: HCURSOR,
) -> Result<(anyremote_session::drag_feedback::Cursor, Vec<u8>)> {
    let mut info = ICONINFO::default();
    // SAFETY: the system owns the cursor; GetIconInfo transfers its bitmap copies.
    unsafe {
        GetIconInfo(HICON(cursor.0), &mut info)?;
    }
    let mask = Bitmap(info.hbmMask);
    let color = (!info.hbmColor.is_invalid()).then_some(Bitmap(info.hbmColor));
    let mask = plane(mask.0)?;
    let width = mask.width;
    let height = if color.is_some() {
        mask.height
    } else {
        mask.height / 2
    };
    let shape = anyremote_session::drag_feedback::Cursor {
        size: [width as u32, height as u32],
        hotspot: [info.xHotspot, info.yHotspot],
        color: color.is_some(),
    };
    let mut bytes = if let Some(color) = color {
        let color = plane(color.0)?;
        ensure!(
            (color.width, color.height) == (width, height),
            "inconsistent cursor planes"
        );
        color.bgra
    } else {
        ensure!(height * 2 == mask.height, "invalid monochrome cursor");
        Vec::new()
    };
    let start = bytes.len();
    let stride = width.div_ceil(16) * 2;
    bytes.resize(start + stride * mask.height, 0);
    for (y, row) in mask.bgra.chunks_exact(width * 4).enumerate() {
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            if pixel[0] != 0 {
                bytes[start + y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    Ok((shape, bytes))
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as _,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn has_inversion(icon: &OwnedIcon) -> Result<bool> {
    let mut info = ICONINFO::default();
    // SAFETY: icon remains owned; ICONINFO receives independent owned bitmaps.
    unsafe { GetIconInfo(icon.0, &mut info) }.context("inspect icon mask")?;
    let mask = Bitmap(info.hbmMask);
    let color = (!info.hbmColor.is_invalid()).then_some(Bitmap(info.hbmColor));
    let mask = plane(mask.0)?;
    if let Some(color) = color {
        let color = plane(color.0)?;
        ensure!(
            color.width == mask.width && color.height == mask.height,
            "inconsistent icon planes"
        );
        // Alpha icons use AC_SRC_OVER and ignore their legacy AND mask.
        if color
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 0)
        {
            return Ok(false);
        }
        Ok(mask
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(color.bgra.as_chunks::<4>().0.iter())
            .any(|(and, xor)| and[0] != 0 && xor[..3].iter().any(|&value| value != 0)))
    } else {
        ensure!(mask.height % 2 == 0, "invalid monochrome icon planes");
        let (and, xor) = mask.bgra.split_at(mask.bgra.len() / 2);
        Ok(and
            .as_chunks::<4>()
            .0
            .iter()
            .zip(xor.as_chunks::<4>().0.iter())
            .any(|(and, xor)| and[0] != 0 && xor[0] != 0))
    }
}

fn rasterize(icon: &OwnedIcon, edge: u32) -> Result<Option<Icon>> {
    // AND/XOR inversion depends on the destination and cannot be encoded as
    // straight RGBA. Reject it before scaling can obscure the original pixels.
    if has_inversion(icon)? {
        return Ok(None);
    }
    let black = render(icon, edge, 0)?;
    let white = render(icon, edge, 255)?;
    let Some(rgba) = straight_rgba(&black, &white) else {
        return Ok(None);
    };
    Ok(Some(Icon {
        width: edge,
        height: edge,
        rgba,
    }))
}

fn render(icon: &OwnedIcon, edge: u32, background: u8) -> Result<Vec<u8>> {
    // SAFETY: This DIB and memory DC are private to the worker. Restore the
    // previous selected object before either RAII owner is released.
    unsafe {
        let info = bitmap_info(edge as i32, edge as i32);
        let mut bits = std::ptr::null_mut();
        let bitmap = Bitmap(CreateDIBSection(
            None,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )?);
        let dc = Dc(CreateCompatibleDC(None));
        ensure!(!dc.0.is_invalid(), "create icon render DC");
        let bytes = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (edge * edge * 4) as usize);
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[background, background, background, 255]);
        }
        let old = SelectObject(dc.0, bitmap.0.into());
        ensure!(
            !old.is_invalid() && old.0 as isize != -1,
            "select icon render bitmap"
        );
        let drawn = DrawIconEx(
            dc.0,
            0,
            0,
            icon.0,
            edge as i32,
            edge as i32,
            0,
            None,
            DI_NORMAL | DI_NOMIRROR,
        );
        let flushed = GdiFlush();
        SelectObject(dc.0, old);
        drawn.context("render icon")?;
        ensure!(flushed.as_bool(), "flush icon render");
        Ok(bytes.to_vec())
    }
}

fn straight_rgba(black: &[u8], white: &[u8]) -> Option<Vec<u8>> {
    // `has_inversion` already rejected legacy AND/XOR screen-inversion planes on
    // the unscaled icon. Allow up to 4 LSBs of per-channel rounding divergence
    // produced by GDI `DrawIconEx` bilinear scaling onto black vs. white DIBs.
    const MAX_CHANNEL_ROUNDING_DIFF: u16 = 4;

    let mut rgba = Vec::with_capacity(black.len());
    for (black, white) in black
        .as_chunks::<4>()
        .0
        .iter()
        .zip(white.as_chunks::<4>().0)
    {
        let d0 = u16::from(white[0].checked_sub(black[0])?);
        let d1 = u16::from(white[1].checked_sub(black[1])?);
        let d2 = u16::from(white[2].checked_sub(black[2])?);
        let min_d = d0.min(d1).min(d2);
        let max_d = d0.max(d1).max(d2);
        if max_d - min_d > MAX_CHANNEL_ROUNDING_DIFF {
            return None;
        }

        let difference = (d0 + d1 + d2 + 1) / 3;
        let alpha = 255 - difference;
        for &channel in [black[2], black[1], black[0]].iter() {
            let value = u16::from(channel);
            if value > alpha + MAX_CHANNEL_ROUNDING_DIFF {
                return None;
            }
            let clamped = value.min(alpha);
            rgba.push((clamped * 255 + alpha / 2).checked_div(alpha).unwrap_or(0) as u8);
        }
        rgba.push(alpha as u8);
    }
    Some(rgba)
}

#[cfg(test)]
#[path = "window_icon_tests.rs"]
mod tests;
