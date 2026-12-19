//! Applies synced remote cursor shapes onto the mapped video surface.
//!
//! Standard Windows cursors use native shared `LR_SHARED` handles (matching
//! local DPI and theme with zero allocations). Custom cursors build a private
//! `HCURSOR` via `CreateIconIndirect` and destroy it cleanly on replace/drop.
use super::current;
use anyhow::{Result, ensure};
use anyremote_session::{CursorShape, StandardCursor};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, HBITMAP,
        },
        UI::WindowsAndMessaging::{
            CreateIconIndirect, DestroyCursor, GetCursorPos, HCURSOR, HTCLIENT, ICONINFO,
            IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
            IDC_PERSON, IDC_PIN, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
            IDC_UPARROW, IDC_WAIT, IMAGE_CURSOR, LR_SHARED, LoadImageW, SetCursor, WindowFromPoint,
        },
    },
    core::PCWSTR,
};

struct OwnedBitmap(HBITMAP);
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: private DIB/bitmap no longer selected into any DC.
            unsafe {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
}

pub(super) struct OwnedCursor(HCURSOR);
impl Drop for OwnedCursor {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: CreateIconIndirect returned a private cursor handle.
            unsafe {
                let _ = DestroyCursor(self.0);
            }
        }
    }
}

pub(super) enum RemoteCursor {
    Default,
    Standard(HCURSOR),
    Hidden,
    Custom(OwnedCursor),
}

impl Default for RemoteCursor {
    fn default() -> Self {
        Self::Default
    }
}

impl RemoteCursor {
    fn handle(&self) -> Option<Option<HCURSOR>> {
        match self {
            Self::Default => None,
            Self::Standard(cursor) => Some(Some(*cursor)),
            Self::Hidden => Some(None),
            Self::Custom(cursor) => Some(Some(cursor.0)),
        }
    }

    pub(super) fn apply_if_set(&self) -> bool {
        let Some(handle) = self.handle() else {
            return false;
        };
        // SAFETY: handle is either None (hide), LR_SHARED system handle, or
        // owned by self for the duration of SetCursor.
        unsafe {
            SetCursor(handle);
        }
        true
    }
}

fn standard_id(kind: StandardCursor) -> PCWSTR {
    match kind {
        StandardCursor::Arrow => IDC_ARROW,
        StandardCursor::IBeam => IDC_IBEAM,
        StandardCursor::Wait => IDC_WAIT,
        StandardCursor::Cross => IDC_CROSS,
        StandardCursor::UpArrow => IDC_UPARROW,
        StandardCursor::SizeNwSe => IDC_SIZENWSE,
        StandardCursor::SizeNeSw => IDC_SIZENESW,
        StandardCursor::SizeWe => IDC_SIZEWE,
        StandardCursor::SizeNs => IDC_SIZENS,
        StandardCursor::SizeAll => IDC_SIZEALL,
        StandardCursor::No => IDC_NO,
        StandardCursor::Hand => IDC_HAND,
        StandardCursor::AppStarting => IDC_APPSTARTING,
        StandardCursor::Help => IDC_HELP,
        StandardCursor::Pin => IDC_PIN,
        StandardCursor::Person => IDC_PERSON,
    }
}

fn load_standard(kind: StandardCursor) -> RemoteCursor {
    // SAFETY: LR_SHARED returns a system-owned handle that must not be destroyed.
    unsafe { LoadImageW(None, standard_id(kind), IMAGE_CURSOR, 0, 0, LR_SHARED) }
        .ok()
        .filter(|h| !h.0.is_null())
        .map(|h| RemoteCursor::Standard(HCURSOR(h.0)))
        .unwrap_or(RemoteCursor::Default)
}

fn build_custom(
    size: [u32; 2],
    hotspot: [u32; 2],
    masked: bool,
    color: &[u8],
    mask: &[u8],
) -> Result<OwnedCursor> {
    let [w, h] = size;
    ensure!(
        (1..=64).contains(&w) && (1..=64).contains(&h) && hotspot[0] < w && hotspot[1] < h,
        "custom cursor dimensions out of bounds"
    );
    let has_color = !color.is_empty();
    let color_bmp = if has_color {
        ensure!(
            color.len() == (w as usize) * (h as usize) * 4,
            "invalid custom cursor color buffer"
        );
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: validated top-down 32-bit DIB; copy length matches exact allocation.
        let bmp = unsafe {
            let bmp = OwnedBitmap(CreateDIBSection(
                None,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?);
            std::ptr::copy_nonoverlapping(color.as_ptr(), bits.cast(), color.len());
            bmp
        };
        Some(bmp)
    } else {
        None
    };

    let mask_height = if has_color { h } else { h * 2 };
    let expected_mask = (w as usize).div_ceil(16) * 2 * (mask_height as usize);
    let fallback_mask;
    let mask_bytes = if masked && mask.len() == expected_mask {
        mask
    } else if has_color && !masked && mask.is_empty() {
        fallback_mask = vec![0u8; expected_mask];
        &fallback_mask
    } else {
        anyhow::bail!("invalid custom cursor mask buffer");
    };

    // SAFETY: monochrome WORD-aligned mask plane; CreateIconIndirect copies both bitmaps.
    unsafe {
        let and = OwnedBitmap(CreateBitmap(
            w as i32,
            mask_height as i32,
            1,
            1,
            Some(mask_bytes.as_ptr().cast()),
        ));
        ensure!(!and.0.is_invalid(), "cannot create custom cursor mask");
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: false.into(),
            xHotspot: hotspot[0],
            yHotspot: hotspot[1],
            hbmMask: and.0,
            hbmColor: color_bmp.as_ref().map(|b| b.0).unwrap_or_default(),
        })?;
        Ok(OwnedCursor(HCURSOR(icon.0)))
    }
}

pub(super) fn from_shape(shape: &CursorShape) -> RemoteCursor {
    match shape {
        CursorShape::Standard(kind) => load_standard(*kind),
        CursorShape::Hidden => RemoteCursor::Hidden,
        CursorShape::Custom {
            size,
            hotspot,
            masked,
            color,
            mask,
        } => build_custom(*size, *hotspot, *masked, color, mask)
            .map(RemoteCursor::Custom)
            .unwrap_or_else(|_| load_standard(StandardCursor::Arrow)),
    }
}

pub(super) fn handle_set_cursor(lparam: LPARAM) -> bool {
    let hit = (lparam.0 & 0xffff) as u16 as u32;
    if hit != HTCLIENT {
        return false;
    }
    current()
        .remote_cursor
        .try_borrow()
        .is_ok_and(|cursor| cursor.apply_if_set())
}

pub(super) fn apply_if_hovered(surface: HWND) {
    if current()
        .feedback
        .try_borrow()
        .is_ok_and(|f| f.sync_cursor())
    {
        return;
    }
    let mut pt = POINT::default();
    // SAFETY: read-only physical pointer hit test on our own GUI thread.
    let hovered = unsafe {
        GetCursorPos(&mut pt).is_ok() && {
            let under = WindowFromPoint(pt);
            under == surface || current().popup.is_surface(under)
        }
    };
    if hovered {
        let _ = current()
            .remote_cursor
            .try_borrow()
            .map(|c| c.apply_if_set());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_and_hidden_cursor_shapes_construct_cleanly() {
        assert!(matches!(
            from_shape(&CursorShape::Standard(StandardCursor::IBeam)),
            RemoteCursor::Standard(_)
        ));
        assert!(matches!(
            from_shape(&CursorShape::Standard(StandardCursor::Hand)),
            RemoteCursor::Standard(_)
        ));
        assert!(matches!(
            from_shape(&CursorShape::Hidden),
            RemoteCursor::Hidden
        ));
    }
}
