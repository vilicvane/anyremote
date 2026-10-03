//! A carrier reuses its presentation bitmap until its physical size changes.
use anyhow::{Result, ensure};
use windows::Win32::Graphics::Gdi::*;

pub struct BackBuffer {
    pub dc: HDC,
    pub size: [i32; 2],
    bitmap: HBITMAP,
    original: HGDIOBJ,
}
impl BackBuffer {
    pub fn new(target: HDC, size: [i32; 2]) -> Result<Self> {
        unsafe {
            ensure!(size[0] > 0 && size[1] > 0, "empty presentation buffer");
            let dc = CreateCompatibleDC(Some(target));
            ensure!(!dc.0.is_null(), "create presentation DC");
            let bitmap = CreateCompatibleBitmap(target, size[0], size[1]);
            if bitmap.0.is_null() {
                let _ = DeleteDC(dc);
                anyhow::bail!("create presentation bitmap");
            }
            let original = SelectObject(dc, bitmap.into());
            Ok(Self {
                dc,
                size,
                bitmap,
                original,
            })
        }
    }
}
impl Drop for BackBuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.original);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}
