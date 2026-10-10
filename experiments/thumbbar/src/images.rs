//! Own the pixels, not another process's handles. Preserve the AND/XOR mask.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::mem::size_of;
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Controls::*, WindowsAndMessaging::*},
};

pub struct OwnedIcon(pub HICON);
impl Drop for OwnedIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

pub struct OwnedList(pub HIMAGELIST);
impl Drop for OwnedList {
    fn drop(&mut self) {
        unsafe {
            let _ = ImageList_Destroy(Some(self.0));
        }
    }
}

struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_invalid() {
                let _ = DeleteObject(self.0.into());
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plane {
    pub width: i32,
    pub height: i32,
    /// Top-down BGRA pixels. Mask planes are expanded to black/white BGRA.
    pub bgra: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconPixels {
    pub color: Option<Plane>,
    /// Monochrome icons retain the doubled-height AND/XOR bitmap here.
    pub mask: Plane,
}

unsafe fn plane(bitmap: HBITMAP) -> Result<Plane> {
    unsafe {
        let mut object = BITMAP::default();
        ensure!(
            GetObjectW(
                bitmap.into(),
                size_of::<BITMAP>() as _,
                Some((&mut object as *mut BITMAP).cast())
            ) > 0,
            "GetObjectW"
        );
        ensure!(
            (1..=512).contains(&object.bmWidth) && (1..=1024).contains(&object.bmHeight),
            "bounded lab image dimensions"
        );
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as _,
                biWidth: object.bmWidth,
                biHeight: -object.bmHeight,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bytes = vec![0; (object.bmWidth * object.bmHeight * 4) as usize];
        let dc = GetDC(None);
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            object.bmHeight as _,
            Some(bytes.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        ensure!(rows == object.bmHeight, "GetDIBits returned {rows}");
        Ok(Plane {
            width: object.bmWidth,
            height: object.bmHeight,
            bgra: bytes,
        })
    }
}

/// Snapshot a live icon into owned color and mask pixels.
///
/// # Safety
/// `icon` must remain a valid icon throughout the call, without concurrent destruction.
pub unsafe fn copy_icon(icon: HICON) -> Result<IconPixels> {
    unsafe {
        // Copy before returning to the caller, which may immediately DestroyIcon.
        let copy = OwnedIcon(CopyIcon(icon)?);
        let mut info = ICONINFO::default();
        GetIconInfo(copy.0, &mut info)?;
        let color = Bitmap(info.hbmColor);
        let mask = Bitmap(info.hbmMask);
        Ok(IconPixels {
            color: if color.0.is_invalid() {
                None
            } else {
                Some(plane(color.0)?)
            },
            mask: plane(mask.0)?,
        })
    }
}

/// Snapshot a live, process-local image list.
///
/// # Safety
/// `list` must belong to this process and remain valid and unchanged during the call.
pub unsafe fn copy_list(list: HIMAGELIST) -> Result<Vec<IconPixels>> {
    unsafe {
        // Must execute in the process that owns this HIMAGELIST.
        let copy = OwnedList(ImageList_Duplicate(list));
        ensure!(!copy.0.is_invalid(), "ImageList_Duplicate");
        let count = ImageList_GetImageCount(copy.0);
        ensure!((0..=32).contains(&count), "bounded lab image count");
        (0..count)
            .map(|i| {
                let icon = OwnedIcon(ImageList_GetIcon(copy.0, i, ILD_TRANSPARENT));
                copy_icon(icon.0)
            })
            .collect()
    }
}

pub fn colored_icon(seed: u8) -> Result<OwnedIcon> {
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as _,
                biWidth: 32,
                biHeight: -32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let color = Bitmap(CreateDIBSection(
            None,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )?);
        let bytes = std::slice::from_raw_parts_mut(bits.cast::<u8>(), 32 * 32 * 4);
        for (i, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let alpha = if (i % 32 + i / 32) % 7 == 0 { 128 } else { 255 };
            pixel.copy_from_slice(&[seed / 2, alpha / 2, seed.min(alpha), alpha]);
        }
        let zeros = [0u8; 128];
        let mask = Bitmap(CreateBitmap(32, 32, 1, 1, Some(zeros.as_ptr().cast())));
        Ok(OwnedIcon(CreateIconIndirect(&ICONINFO {
            fIcon: TRUE,
            hbmMask: mask.0,
            hbmColor: color.0,
            ..Default::default()
        })?))
    }
}

pub fn colored_list(seed: u8) -> Result<OwnedList> {
    unsafe {
        let list = OwnedList(ImageList_Create(32, 32, ILC_COLOR32, 3, 0));
        ensure!(!list.0.is_invalid(), "ImageList_Create");
        for i in 0..3 {
            let icon = colored_icon(seed.wrapping_add(i * 40))?;
            ensure!(
                ImageList_ReplaceIcon(list.0, -1, icon.0) == i as i32,
                "ImageList_ReplaceIcon"
            );
        }
        Ok(list)
    }
}
