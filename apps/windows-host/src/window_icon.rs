//! Icon pixels for an already-authorized native window lifetime.
//!
//! Run on the catalog worker, never its actor or the target's UI thread. Message
//! queries share one budget; file/resource extraction also stays off the actor.

use anyhow::{Context, Result, ensure};
use anyremote_windows_control::TrackedWindow;
use std::{
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, SIZE},
        Graphics::Gdi::*,
        Storage::EnhancedStorage::PKEY_AppUserModel_RelaunchIconResource,
        System::{
            Environment::ExpandEnvironmentStringsW,
            Threading::{
                GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                FOLDERID_AppsFolder, IShellItemImageFactory, KF_FLAG_DONT_VERIFY,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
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
const MAX_RELAUNCH_ICON_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ICON_LOCATION_CHARS: usize = 32768;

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
    // Match Windows Explorer taskbar precedence: an explicit per-window
    // PKEY_AppUserModel_RelaunchIconResource (used by multi-profile browsers,
    // PWAs, and Shell-integrated apps) takes priority over WM_GETICON.
    if let Some(icon) = relaunch_icon_resource(target, edge)? {
        target.validate()?;
        return Ok(Some(icon));
    }
    let deadline = Instant::now() + MESSAGE_BUDGET;
    let mut owned = None;
    let mut from_big_message = false;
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
            from_big_message = kind == ICON_BIG;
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
    let window_edge = owned.as_ref().and_then(icon_native_edge).unwrap_or(0);
    // Keep custom high-res WM_GETICON(ICON_BIG) artwork (e.g. browser profile
    // badges), but upgrade tiny 16px/32px or class/small fallbacks when the
    // executable or MSIX package provides a sharper resource.
    let should_probe_image =
        owned.is_none() || window_edge <= 32 || (!from_big_message && window_edge < edge.min(64));
    if should_probe_image {
        let effective_pid = crate::app_identity::hosted_uwp_pid(target.hwnd(), snapshot.pid);
        if let Some(proc_icon) = process_icon(target, effective_pid, edge)? {
            let proc_edge = icon_native_edge(&proc_icon).unwrap_or(0);
            if owned.is_none() || proc_edge > window_edge {
                owned = Some(proc_icon);
            }
        }
        let current_edge = owned.as_ref().and_then(icon_native_edge).unwrap_or(0);
        if (owned.is_none() || current_edge <= 32)
            && let Some((pkg_icon, pkg_source_edge)) =
                packaged_process_icon_with_source(target, effective_pid, edge)?
            && (owned.is_none() || pkg_source_edge > current_edge)
        {
            target.validate()?;
            return Ok(Some(pkg_icon));
        }
    }
    let pixels = owned
        .map(|icon| {
            // Avoid blurry GDI upscaling when the native HICON is already
            // crisp (e.g. a 64x64 profile icon under a 128px ceiling).
            let render_edge = icon_native_edge(&icon)
                .map(|native| native.clamp(16, edge))
                .unwrap_or(edge);
            rasterize(&icon, render_edge)
        })
        .transpose()?
        .flatten();
    // A late answer from an old/replaced HWND is never a publishable icon.
    target.validate()?;
    Ok(pixels)
}

pub(crate) fn read_apps_folder_icon(aumid: &str, edge: u32) -> Result<Option<Icon>> {
    Ok(read_apps_folder_icon_with_source(aumid, edge)?.map(|(icon, _)| icon))
}

fn read_apps_folder_icon_with_source(aumid: &str, edge: u32) -> Result<Option<(Icon, u32)>> {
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

    Ok(shell_factory_icon(&factory, edge)?.map(|(icon, _)| icon))
}

fn shell_factory_icon(factory: &IShellItemImageFactory, edge: u32) -> Result<Option<(Icon, u32)>> {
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

    let source_edge = width.max(height);
    if width <= edge && height <= edge {
        // Keep the icon at its own natural square extent instead of shrinking
        // it inside wide transparent margins when the Shell returns e.g. 64px.
        let out_edge = source_edge;
        let offset_x = ((out_edge - width) / 2) as usize;
        let offset_y = ((out_edge - height) / 2) as usize;
        let mut rgba = vec![0u8; (out_edge * out_edge * 4) as usize];

        for (y, row) in plane.bgra.chunks_exact(plane.width * 4).enumerate() {
            let dst_row_start = ((offset_y + y) * (out_edge as usize) + offset_x) * 4;
            for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
                let alpha = if all_zero_alpha { 255 } else { px[3] };
                let dst = dst_row_start + x * 4;
                rgba[dst..dst + 4].copy_from_slice(&[px[2], px[1], px[0], alpha]);
            }
        }

        return Ok(Some((
            Icon {
                width: out_edge,
                height: out_edge,
                rgba,
            },
            source_edge,
        )));
    }

    // Premultiplied area-box downsampling preserves sharp icon detail and
    // avoids transparent-edge color fringing or nearest-neighbor aliasing.
    let dst_w = ((width * edge + source_edge / 2) / source_edge).clamp(1, edge);
    let dst_h = ((height * edge + source_edge / 2) / source_edge).clamp(1, edge);
    let offset_x = ((edge - dst_w) / 2) as usize;
    let offset_y = ((edge - dst_h) / 2) as usize;
    let mut rgba = vec![0u8; (edge * edge * 4) as usize];
    let x_scale = f64::from(width) / f64::from(dst_w);
    let y_scale = f64::from(height) / f64::from(dst_h);

    for dy in 0..dst_h {
        let sy0 = f64::from(dy) * y_scale;
        let sy1 = f64::from(dy + 1) * y_scale;
        let iy0 = (sy0.floor() as u32).min(height - 1);
        let iy1 = (sy1.ceil() as u32).min(height);
        let dst_row_start = ((offset_y + dy as usize) * (edge as usize) + offset_x) * 4;

        for dx in 0..dst_w {
            let sx0 = f64::from(dx) * x_scale;
            let sx1 = f64::from(dx + 1) * x_scale;
            let ix0 = (sx0.floor() as u32).min(width - 1);
            let ix1 = (sx1.ceil() as u32).min(width);
            let mut premul = [0.0f64; 3];
            let mut alpha_sum = 0.0f64;
            let mut weight_sum = 0.0f64;

            for sy in iy0..iy1 {
                let wy = (f64::from(sy + 1).min(sy1) - f64::from(sy).max(sy0)).max(0.0);
                let row = sy as usize * plane.width;
                for sx in ix0..ix1 {
                    let wx = (f64::from(sx + 1).min(sx1) - f64::from(sx).max(sx0)).max(0.0);
                    let w = wx * wy;
                    let px = pixels[row + sx as usize];
                    let a = if all_zero_alpha {
                        1.0
                    } else {
                        f64::from(px[3]) / 255.0
                    };
                    let wa = w * a;
                    premul[0] += f64::from(px[2]) * wa;
                    premul[1] += f64::from(px[1]) * wa;
                    premul[2] += f64::from(px[0]) * wa;
                    alpha_sum += wa;
                    weight_sum += w;
                }
            }

            let dst = dst_row_start + dx as usize * 4;
            if weight_sum > 0.0 && alpha_sum > 0.0 {
                let out_a = ((alpha_sum / weight_sum) * 255.0).round().clamp(0.0, 255.0) as u8;
                let r = (premul[0] / alpha_sum).round().clamp(0.0, 255.0) as u8;
                let g = (premul[1] / alpha_sum).round().clamp(0.0, 255.0) as u8;
                let b = (premul[2] / alpha_sum).round().clamp(0.0, 255.0) as u8;
                rgba[dst..dst + 4].copy_from_slice(&[r, g, b, out_a]);
            }
        }
    }

    Ok(Some((
        Icon {
            width: edge,
            height: edge,
            rgba,
        },
        source_edge,
    )))
}

fn icon_native_edge(icon: &OwnedIcon) -> Option<u32> {
    let mut info = ICONINFO::default();
    // SAFETY: icon remains owned; ICONINFO receives independent owned bitmaps.
    unsafe { GetIconInfo(icon.0, &mut info).ok()? };
    let mask = Bitmap(info.hbmMask);
    let color = (!info.hbmColor.is_invalid()).then_some(Bitmap(info.hbmColor));
    let mut object = BITMAP::default();
    let (target, monochrome) = match &color {
        Some(bmp) => (bmp.0, false),
        None => (mask.0, true),
    };
    // SAFETY: target is an owned bitmap from GetIconInfo.
    let read = unsafe {
        GetObjectW(
            target.into(),
            size_of::<BITMAP>() as _,
            Some((&mut object as *mut BITMAP).cast()),
        )
    };
    if read <= 0 || object.bmWidth <= 0 || object.bmHeight <= 0 {
        return None;
    }
    let width = object.bmWidth as u32;
    let height = if monochrome {
        (object.bmHeight as u32) / 2
    } else {
        object.bmHeight as u32
    };
    Some(width.max(height))
}

fn packaged_process_icon_with_source(
    target: &TrackedWindow,
    pid: u32,
    edge: u32,
) -> Result<Option<(Icon, u32)>> {
    target.validate()?;

    let mut aumid = None;
    // SAFETY: query-limited handle to read package AppUserModelId for the live window's process.
    if let Ok(process) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        let process = Process(process);
        target.validate()?;
        aumid = crate::app_identity::process_aumid(process.0);
    }

    // UWP ApplicationFrameWindow exposes its packaged PKEY_AppUserModel_ID
    // immediately on creation—even before its hosted CoreWindow attaches.
    if aumid.is_none() {
        target.validate()?;
        aumid = crate::app_identity::window_explicit_aumid(target.hwnd())
            .filter(|id| crate::app_identity::is_packaged_aumid(id));
    }

    let Some(aumid) = aumid else {
        return Ok(None);
    };
    read_apps_folder_icon_with_source(&aumid, edge)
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
    extract_file_index(path, 0, edge)
}

fn extract_file_index(path: &[u16], index: i32, edge: u32) -> Option<OwnedIcon> {
    let try_extract = |idx: i32| -> Option<OwnedIcon> {
        let mut icon = HICON::default();
        // SAFETY: default PE/icon extraction receives a terminated path from the
        // authorized source, without executing the image or a shell extension.
        let result = unsafe {
            SHDefExtractIconW(PCWSTR(path.as_ptr()), idx, 0, Some(&mut icon), None, edge)
        };
        let owned = (!icon.is_invalid()).then_some(OwnedIcon(icon));
        if result.is_ok() { owned } else { None }
    };
    if let Some(icon) = try_extract(index) {
        return Some(icon);
    }
    // Win32 treats iIndex == -1 as a sentinel for icon counting rather than
    // resource ID 1; fall back to index 0 when -1 returns no icon handle.
    if index == -1 {
        return try_extract(0);
    }
    None
}

/// Parses a Windows icon location string (`"path",index`, `path,index`, or `path`)
/// without invoking mutable Shell path APIs. Preserves commas inside quoted paths.
fn parse_icon_location(raw: &str) -> Option<(String, i32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ICON_LOCATION_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let close = after_open.find('"')?;
        let path = &after_open[..close];
        if path.is_empty() {
            return None;
        }
        let rest = after_open[close + 1..].trim();
        if rest.is_empty() {
            if !is_allowed_icon_resource_extension(Path::new(path))
                && let Some((inner, right)) = path.rsplit_once(',')
                && let Ok(index) = right.trim().parse::<i32>()
            {
                let inner_path = inner.trim();
                if !inner_path.is_empty() {
                    return Some((inner_path.to_owned(), index));
                }
            }
            return Some((path.to_owned(), 0));
        }
        let idx = rest.strip_prefix(',')?.trim();
        let index = idx.parse::<i32>().ok()?;
        return Some((path.to_owned(), index));
    }
    if let Some((left, right)) = trimmed.rsplit_once(',')
        && let Ok(index) = right.trim().parse::<i32>()
    {
        let path = left.trim();
        if path.is_empty() || path.contains('"') {
            return None;
        }
        return Some((path.to_owned(), index));
    }
    if trimmed.contains('"') {
        return None;
    }
    Some((trimmed.to_owned(), 0))
}

fn expand_env_vars(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return Some(raw.to_owned());
    }
    let wide: Vec<u16> = raw.encode_utf16().chain(Some(0)).collect();
    if wide.len() > MAX_ICON_LOCATION_CHARS {
        return None;
    }
    // SAFETY: read-only size query on a NUL-terminated UTF-16 string.
    let needed = unsafe { ExpandEnvironmentStringsW(PCWSTR(wide.as_ptr()), None) };
    if needed == 0 || needed as usize > MAX_ICON_LOCATION_CHARS {
        return None;
    }
    let mut out = vec![0u16; needed as usize];
    // SAFETY: `out` has the exact UTF-16 capacity reported by the size query.
    let written = unsafe { ExpandEnvironmentStringsW(PCWSTR(wide.as_ptr()), Some(&mut out)) };
    if written == 0 || written as usize > out.len() {
        return None;
    }
    let end = out[..written as usize]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(written as usize);
    let expanded = String::from_utf16(&out[..end]).ok()?;
    if expanded.is_empty() || expanded.contains('%') || expanded.chars().any(char::is_control) {
        return None;
    }
    Some(expanded)
}

fn is_allowed_icon_resource_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("ico")
            || ext.eq_ignore_ascii_case("exe")
            || ext.eq_ignore_ascii_case("dll")
            || ext.eq_ignore_ascii_case("mun")
            || ext.eq_ignore_ascii_case("icl")
    })
}

fn resolve_relaunch_icon_path(raw: &str) -> Option<(PathBuf, i32)> {
    let (raw_path, index) = parse_icon_location(raw)?;
    let expanded = expand_env_vars(&raw_path)?;
    let path = PathBuf::from(expanded);
    if !is_allowed_icon_resource_extension(&path) || !crate::local_executable::lexical(&path) {
        return None;
    }
    Some((path, index))
}

fn read_window_relaunch_icon_resource_string(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<String> {
    // SAFETY: read-only Shell property query for an already-authorized top-level HWND.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.ok()?;
    // SAFETY: `store` is live and `PKEY_AppUserModel_RelaunchIconResource` is static.
    let value = unsafe { store.GetValue(&PKEY_AppUserModel_RelaunchIconResource) }.ok()?;
    if value.is_empty() {
        return None;
    }
    let text = value.to_string();
    let trimmed = text.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= MAX_ICON_LOCATION_CHARS
        && !trimmed.chars().any(char::is_control))
    .then(|| trimmed.to_owned())
}

fn relaunch_icon_resource(target: &TrackedWindow, edge: u32) -> Result<Option<Icon>> {
    target.validate()?;
    let Some(raw) = read_window_relaunch_icon_resource_string(target.hwnd()) else {
        return Ok(None);
    };
    target.validate()?;
    let Some((path, index)) = resolve_relaunch_icon_path(&raw) else {
        return Ok(None);
    };
    // Pin the full local directory chain and leaf file on a fixed drive so
    // untrusted window properties cannot leak NTLM credentials to UNC paths
    // or swap symlinks/junctions between check and extraction.
    let Some(pins) = crate::local_executable::retain(&path, false, true) else {
        return Ok(None);
    };
    let Some(length) = pins
        .last()
        .and_then(|file| file.metadata().ok())
        .map(|m| m.len())
    else {
        return Ok(None);
    };
    if length == 0 || length > MAX_RELAUNCH_ICON_BYTES {
        return Ok(None);
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if let Some(icon) = extract_file_index(&wide, index, edge) {
        let render_edge = icon_native_edge(&icon)
            .map(|native| native.clamp(16, edge))
            .unwrap_or(edge);
        if let Ok(Some(pixels)) = rasterize(&icon, render_edge) {
            target.validate()?;
            return Ok(Some(pixels));
        }
    }
    if index == 0
        && let Ok(Some(pixels)) = read_shell_file_icon_wide(&wide, edge)
    {
        target.validate()?;
        return Ok(Some(pixels));
    }
    Ok(None)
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
