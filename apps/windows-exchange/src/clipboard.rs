use crate::{
    Scope,
    files::{Staged, wide_path},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::exchange::{MAX_FILES, MAX_TEXT};
use std::{mem::size_of, path::PathBuf};
use windows::{
    Win32::{
        Foundation::*,
        System::{DataExchange::*, Memory::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

const UNICODE_TEXT: u32 = 13;
const FILE_DROP: u32 = 15;

pub(crate) enum Content {
    Text(String),
    Files(Vec<PathBuf>),
}
pub(crate) enum Received {
    Text(String),
    Files(Staged),
}

struct Window(HWND);
impl Window {
    fn new() -> Result<Self> {
        #[cfg(test)]
        crate::native_tests::require_private_desktop()?;
        // SAFETY: message-only STATIC is owned and destroyed by this thread.
        Ok(Self(unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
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
        }))
    }
    fn open(&self) -> Result<Opened> {
        // SAFETY: the HWND and the opening thread outlive the clipboard guard.
        unsafe { OpenClipboard(Some(self.0))? };
        Ok(Opened)
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the worker owns this window on the current thread.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
struct Opened;
impl Drop for Opened {
    fn drop(&mut self) {
        // SAFETY: guard is created immediately after successful OpenClipboard.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
struct Locked(HGLOBAL);
impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: this guard holds one successful GlobalLock.
        unsafe {
            let _ = GlobalUnlock(self.0);
        }
    }
}
struct Allocation(HGLOBAL);
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: untransferred movable global allocation belongs to this worker.
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

pub(crate) fn read(scope: &Scope) -> Result<Content> {
    let window = Window::new()?;
    let _open = window.open()?;
    scope.check()?;
    // SAFETY: these clipboard handles belong to the currently opened station.
    // DragQueryFile specifies its output capacity, and GlobalSize bounds text.
    unsafe {
        if IsClipboardFormatAvailable(FILE_DROP).is_ok() {
            let drop = HDROP(GetClipboardData(FILE_DROP)?.0);
            let count = DragQueryFileW(drop, u32::MAX, None) as usize;
            ensure!(
                (1..=MAX_FILES).contains(&count),
                "clipboard file count exceeds limit"
            );
            let mut paths = Vec::with_capacity(count);
            for index in 0..count as u32 {
                let len = DragQueryFileW(drop, index, None) as usize;
                ensure!((1..=32767).contains(&len), "invalid clipboard path length");
                let mut path = vec![0; len + 1];
                ensure!(
                    DragQueryFileW(drop, index, Some(&mut path)) as usize == len,
                    "clipboard file list changed"
                );
                paths.push(PathBuf::from(String::from_utf16(&path[..len])?));
            }
            return Ok(Content::Files(paths));
        }
        let memory = HGLOBAL(
            GetClipboardData(UNICODE_TEXT)
                .context("clipboard contains no Unicode text or files")?
                .0,
        );
        let bytes = GlobalSize(memory);
        ensure!(
            (2..=2 * (MAX_TEXT as usize + 1)).contains(&bytes),
            "clipboard text exceeds limit"
        );
        let data = GlobalLock(memory).cast::<u16>();
        ensure!(!data.is_null(), "cannot read clipboard text");
        let _lock = Locked(memory);
        let units = std::slice::from_raw_parts(data, bytes / 2);
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .context("unterminated clipboard text")?;
        let text = String::from_utf16(&units[..end])?;
        ensure!(
            text.len() as u64 <= MAX_TEXT,
            "clipboard text exceeds limit"
        );
        Ok(Content::Text(text))
    }
}

pub(crate) fn publish(content: &Received, scope: &Scope) -> Result<()> {
    let (format, bytes) = match content {
        Received::Text(text) => {
            ensure!(
                text.len() as u64 <= MAX_TEXT && !text.contains('\0'),
                "invalid clipboard text"
            );
            (
                UNICODE_TEXT,
                text.encode_utf16()
                    .chain(Some(0))
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            )
        }
        Received::Files(batch) => {
            let header = DROPFILES {
                pFiles: size_of::<DROPFILES>() as u32,
                fWide: true.into(),
                ..Default::default()
            };
            let mut bytes = vec![0u8; size_of::<DROPFILES>()];
            // SAFETY: the buffer has the full structure size, with no alignment requirement.
            unsafe {
                std::ptr::write_unaligned(bytes.as_mut_ptr().cast::<DROPFILES>(), header);
            }
            for path in &batch.paths {
                bytes.extend(
                    wide_path(path)
                        .into_iter()
                        .chain(Some(0))
                        .flat_map(u16::to_le_bytes),
                );
            }
            bytes.extend([0, 0]);
            (FILE_DROP, bytes)
        }
    };
    let window = Window::new()?;
    // SAFETY: prepare the complete allocation before opening or emptying the
    // clipboard. User32 owns it only after SetClipboardData succeeds.
    unsafe {
        let allocation = Allocation(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
        let dst = GlobalLock(allocation.0).cast::<u8>();
        ensure!(!dst.is_null(), "cannot allocate clipboard data");
        let lock = Locked(allocation.0);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        drop(lock);
        let _open = window.open()?;
        scope.begin_publication()?;
        EmptyClipboard()?;
        SetClipboardData(format, Some(HANDLE(allocation.0.0)))?;
        std::mem::forget(allocation);
    }
    Ok(())
}
