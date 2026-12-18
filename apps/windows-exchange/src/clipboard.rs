use crate::{
    Scope,
    files::{Staged, wide_path},
    image_codec::{self, ClipboardImage},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::exchange::{MAX_FILES, MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS_RGBA, MAX_TEXT};
use std::{mem::size_of, path::PathBuf};
use windows::{
    Win32::{
        Foundation::*,
        System::{DataExchange::*, Memory::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

const DIB: u32 = 8;
const UNICODE_TEXT: u32 = 13;
const FILE_DROP: u32 = 15;
const DIBV5: u32 = 17;

pub(crate) enum Content {
    Text(String),
    Image(ClipboardImage),
    Files(Vec<PathBuf>),
}
pub(crate) enum Received {
    Text(String),
    Image(ClipboardImage),
    Files(Staged),
}

fn png_format() -> Result<u32> {
    // SAFETY: static wide literal; Windows returns a session-stable clipboard atom.
    let format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    ensure!(format != 0, "cannot register PNG clipboard format");
    Ok(format)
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
impl Allocation {
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        // SAFETY: allocates movable global storage owned by this guard until handed to User32.
        unsafe {
            let allocation = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let dst = GlobalLock(allocation.0).cast::<u8>();
            ensure!(!dst.is_null(), "cannot allocate clipboard data");
            let _lock = Locked(allocation.0);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            Ok(allocation)
        }
    }
}
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: untransferred movable global allocation belongs to this worker.
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

unsafe fn read_clipboard_bytes(format: u32, max_bytes: usize) -> Result<Vec<u8>> {
    // SAFETY: caller holds the open clipboard guard for the current window station.
    unsafe {
        let memory = HGLOBAL(GetClipboardData(format)?.0);
        let bytes = GlobalSize(memory);
        ensure!(
            (1..=max_bytes).contains(&bytes),
            "clipboard payload size out of range"
        );
        let data = GlobalLock(memory).cast::<u8>();
        ensure!(!data.is_null(), "cannot lock clipboard payload");
        let _lock = Locked(memory);
        Ok(std::slice::from_raw_parts(data, bytes).to_vec())
    }
}

pub(crate) fn read(scope: &Scope) -> Result<Content> {
    let png = png_format()?;
    let window = Window::new()?;
    let _open = window.open()?;
    scope.check()?;
    // SAFETY: these clipboard handles belong to the currently opened station.
    // DragQueryFile specifies its output capacity, and GlobalSize bounds buffers.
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

        if IsClipboardFormatAvailable(png).is_ok() {
            let raw = read_clipboard_bytes(png, MAX_IMAGE_BYTES as usize)?;
            if let Ok(image) = image_codec::decode_png(&raw) {
                return Ok(Content::Image(image));
            }
        }

        let max_dib = (MAX_IMAGE_PIXELS_RGBA as usize).saturating_add(4096);
        for dib_format in [DIBV5, DIB] {
            if IsClipboardFormatAvailable(dib_format).is_ok() {
                let raw = read_clipboard_bytes(dib_format, max_dib)?;
                if let Ok(image) = image_codec::decode_dib(&raw) {
                    return Ok(Content::Image(image));
                }
            }
        }

        let memory = HGLOBAL(
            GetClipboardData(UNICODE_TEXT)
                .context("clipboard contains no Unicode text, image, or files")?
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
    let entries: Vec<(u32, Allocation)> = match content {
        Received::Text(text) => {
            ensure!(
                text.len() as u64 <= MAX_TEXT && !text.contains('\0'),
                "invalid clipboard text"
            );
            let bytes = text
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>();
            vec![(UNICODE_TEXT, Allocation::from_bytes(&bytes)?)]
        }
        Received::Image(image) => {
            let png = png_format()?;
            let dibv5 = image_codec::encode_dibv5(image.width, image.height, &image.rgba)?;
            vec![
                (png, Allocation::from_bytes(&image.png)?),
                (DIBV5, Allocation::from_bytes(&dibv5)?),
            ]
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
            vec![(FILE_DROP, Allocation::from_bytes(&bytes)?)]
        }
    };

    let window = Window::new()?;
    // SAFETY: prepare complete allocations before opening or emptying the
    // clipboard. User32 takes ownership of each handle once SetClipboardData succeeds.
    unsafe {
        let _open = window.open()?;
        scope.begin_publication()?;
        EmptyClipboard()?;
        for (format, allocation) in entries {
            SetClipboardData(format, Some(HANDLE(allocation.0.0)))?;
            std::mem::forget(allocation);
        }
    }
    Ok(())
}
