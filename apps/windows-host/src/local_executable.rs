//! Local drive files used by application discovery, launch and icon extraction.
use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, Prefix},
};
use windows::{Win32::Storage::FileSystem::*, core::PCWSTR};

pub(crate) fn lexical(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return false;
    };
    if parts.next() != Some(Component::RootDir) {
        return false;
    }
    if path.as_os_str().encode_wide().count() >= 32767 {
        return false;
    }
    let mut count = 0;
    for part in parts {
        let Component::Normal(part) = part else {
            return false;
        };
        let Some(text) = part.to_str() else {
            return false;
        };
        let base = text.split('.').next().unwrap_or("").to_ascii_uppercase();
        if text.is_empty()
            || text.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
            || text.ends_with([' ', '.'])
            || matches!(
                base.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && matches!(base.as_bytes()[3], b'1'..=b'9'))
        {
            return false;
        }
        count += 1;
    }
    if count > 128 {
        return false;
    }
    let root = [u16::from(drive), 58, 92, 0];
    // SAFETY: reads a terminated root only; DRIVE_FIXED excludes network drives.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == 3 }
}

/// Pin the complete directory chain without delete sharing. Callers keep the
/// pins while enumerating or parsing a path, preventing a junction-swap traversal.
pub(crate) fn retain(path: &Path, directory: bool, read: bool) -> Option<Vec<File>> {
    if !lexical(path) {
        return None;
    }
    let mut pins = Vec::new();
    for item in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let leaf = item == path;
        let mut options = OpenOptions::new();
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0);
        if leaf && read {
            options.read(true).share_mode(FILE_SHARE_READ.0);
        } else {
            options
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
        }
        let file = options.open(item).ok()?;
        let metadata = file.metadata().ok()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || metadata.is_dir() != (!leaf || directory)
        {
            return None;
        }
        pins.push(file);
    }
    Some(pins)
}

pub(crate) struct Image {
    pub wide: Vec<u16>,
    pub length: u64,
    _files: Vec<File>,
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
            "expected an .exe file"
        );
        let mut files = retain(path, false, true).context("local executable is unavailable")?;
        let file = files.last_mut().context("missing executable file")?;
        let length = file.metadata()?.len();
        let mut dos = [0; 64];
        file.read_exact(&mut dos)?;
        let offset = u64::from(u32::from_le_bytes(dos[60..64].try_into().unwrap()));
        ensure!(
            &dos[..2] == b"MZ" && offset >= 64 && offset + 4 <= length,
            "invalid executable header"
        );
        file.seek(SeekFrom::Start(offset))?;
        let mut signature = [0; 4];
        file.read_exact(&mut signature)?;
        ensure!(signature == *b"PE\0\0", "expected a PE executable");
        let wide = path.as_os_str().encode_wide().chain(Some(0)).collect();
        Ok(Self {
            wide,
            length,
            _files: files,
        })
    }
}
