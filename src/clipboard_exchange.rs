//! Native Windows text/files clipboard. All access is explicit and confined to
//! the calling interactive session; received files live in a fresh directory.
use crate::data_transfer::{Bundle, MAX_FILES, MAX_TEXT};
use anyhow::{Context, Result, ensure};
use std::{mem::size_of, path::PathBuf};
use windows::{
    Win32::{
        Foundation::*,
        System::{DataExchange::*, Memory::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub struct Clipboard {
    window: HWND,
}
impl Clipboard {
    pub fn new() -> Result<Self> {
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("AnyRemote clipboard"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        };
        Ok(Self { window })
    }
    pub fn read(&self) -> Result<Bundle> {
        unsafe {
            OpenClipboard(Some(self.window))?;
            let _close = Open;
            if IsClipboardFormatAvailable(15).is_ok() {
                let h = HDROP(GetClipboardData(15)?.0);
                let count = DragQueryFileW(h, u32::MAX, None) as usize;
                ensure!(
                    (1..=MAX_FILES).contains(&count),
                    "Clipboard file count exceeds limit"
                );
                let mut paths = Vec::with_capacity(count);
                for i in 0..count {
                    let len = DragQueryFileW(h, i as u32, None) as usize;
                    ensure!(len > 0 && len <= 32767, "Invalid clipboard path length");
                    let mut text = vec![0; len + 1];
                    ensure!(
                        DragQueryFileW(h, i as u32, Some(&mut text)) as usize == len,
                        "Clipboard path changed"
                    );
                    paths.push(PathBuf::from(String::from_utf16(&text[..len])?));
                }
                return Ok(Bundle::Files(paths));
            }
            let h = HGLOBAL(
                GetClipboardData(13)
                    .context("Clipboard has no Unicode text or files")?
                    .0,
            );
            let len = GlobalSize(h);
            ensure!(
                (2..=(MAX_TEXT + 1) * 2).contains(&len) && len.is_multiple_of(2),
                "Clipboard text exceeds limit"
            );
            let p = GlobalLock(h).cast::<u16>();
            ensure!(!p.is_null(), "Lock clipboard text");
            let _unlock = Lock(h);
            let text = std::slice::from_raw_parts(p, len / 2);
            let end = text
                .iter()
                .position(|&x| x == 0)
                .context("Clipboard text is not terminated")?;
            let text = String::from_utf16(&text[..end])?;
            ensure!(text.len() <= MAX_TEXT, "Clipboard text exceeds limit");
            Ok(Bundle::Text(text))
        }
    }
    pub fn write(&self, bundle: &Bundle) -> Result<()> {
        let (format, bytes) = match bundle {
            Bundle::Text(text) => {
                ensure!(
                    text.len() <= MAX_TEXT && !text.contains('\0'),
                    "Invalid clipboard text"
                );
                (
                    13,
                    text.encode_utf16()
                        .chain(Some(0))
                        .flat_map(u16::to_le_bytes)
                        .collect::<Vec<_>>(),
                )
            }
            Bundle::Files(paths) => {
                ensure!((1..=MAX_FILES).contains(&paths.len()), "Invalid file count");
                let mut bytes = vec![0u8; size_of::<DROPFILES>()];
                let header = DROPFILES {
                    pFiles: size_of::<DROPFILES>() as u32,
                    fWide: true.into(),
                    ..Default::default()
                };
                unsafe {
                    std::ptr::write_unaligned(bytes.as_mut_ptr().cast::<DROPFILES>(), header);
                }
                for p in paths {
                    let s = p.to_str().context("Invalid file path")?;
                    ensure!(p.is_absolute() && !s.contains('\0'), "Invalid file path");
                    bytes.extend(s.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes));
                }
                bytes.extend([0, 0]);
                (15, bytes)
            }
        };
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
            let mut allocation = Allocation(Some(h));
            let p = GlobalLock(h).cast::<u8>();
            ensure!(!p.is_null(), "Lock clipboard allocation");
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            let _ = GlobalUnlock(h);
            OpenClipboard(Some(self.window))?;
            let _close = Open;
            EmptyClipboard()?;
            SetClipboardData(format, Some(HANDLE(h.0)))?;
            allocation.0 = None; // Windows owns it after successful publication.
        }
        Ok(())
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}
struct Open;
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
struct Lock(HGLOBAL);
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}
struct Allocation(Option<HGLOBAL>);
impl Drop for Allocation {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            unsafe {
                let _ = GlobalFree(Some(h));
            }
        }
    }
}
