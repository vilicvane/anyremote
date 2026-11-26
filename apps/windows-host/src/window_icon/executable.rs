//! Default icon resources of a locally configured executable. No association,
//! shortcut, command-line expansion, image execution or Shell extension lookup.
use super::{Icon, MAX_EDGE, extract_file, rasterize};
use anyhow::{Result, ensure};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Component, Path, Prefix},
};
use windows::{
    Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
    },
    core::PCWSTR,
};

const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;

/// Caller selects this path only from its current local launcher configuration.
/// Run off the actor. Invalid size is a caller error; missing/unreadable resources
/// and paths outside this local executable scope are unavailable, never stock art.
pub(crate) fn read_executable(path: &Path, edge: u32) -> Result<Option<Icon>> {
    ensure!(
        (1..=MAX_EDGE).contains(&edge),
        "icon edge outside supported range"
    );
    let Some(wide) = local_path(path) else {
        return Ok(None);
    };
    // Keep every traversed directory and the file stable while the native
    // extractor opens this path. Reparse points are inspected, never followed.
    let Ok(_retained) = retain_image(path) else {
        return Ok(None);
    };
    Ok(extract_file(&wide, edge).and_then(|icon| rasterize(&icon, edge).ok().flatten()))
}

fn local_path(path: &Path) -> Option<Vec<u16>> {
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    if parts.next()? != Component::RootDir
        || !path.extension()?.to_str()?.eq_ignore_ascii_case("exe")
    {
        return None;
    }
    let mut count = 0;
    for part in parts {
        let Component::Normal(name) = part else {
            return None;
        };
        let units: Vec<_> = name.encode_wide().collect();
        // ADS/device syntax and Win32 trimming must not change the selected file.
        if units.iter().any(|c| matches!(*c, 0 | 58))
            || units.last().is_some_and(|c| matches!(*c, 32 | 46))
        {
            return None;
        }
        count += 1;
    }
    if count == 0 || count > 128 {
        return None;
    }
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.len() >= 32767 {
        return None;
    }
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    // SAFETY: a terminated drive root; query its type before any file access.
    // DRIVE_FIXED (3) excludes UNC/mapped-network, removable and unknown roots.
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
        return None;
    }
    wide.push(0);
    Some(wide)
}

fn retain_image(path: &Path) -> std::io::Result<Vec<File>> {
    use std::os::windows::fs::MetadataExt;
    let reject = || std::io::Error::other("launcher icon requires a local regular PE image");
    let mut retained = Vec::new();
    let ancestors: Vec<_> = path.ancestors().collect();
    for item in ancestors.into_iter().rev() {
        let leaf = item == path;
        let mut options = OpenOptions::new();
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0);
        if leaf {
            options.read(true).share_mode(FILE_SHARE_READ.0);
        } else {
            options
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
        }
        let mut file = options.open(item)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || if leaf {
                !metadata.is_file()
            } else {
                !metadata.is_dir()
            }
        {
            return Err(reject());
        }
        if leaf {
            if !(64..=MAX_IMAGE_BYTES).contains(&metadata.len()) {
                return Err(reject());
            }
            let mut dos = [0u8; 64];
            file.read_exact(&mut dos)?;
            let pe = u64::from(u32::from_le_bytes(dos[60..64].try_into().unwrap()));
            if &dos[..2] != b"MZ" || pe < 64 || pe + 4 > metadata.len() {
                return Err(reject());
            }
            file.seek(SeekFrom::Start(pe))?;
            let mut signature = [0u8; 4];
            file.read_exact(&mut signature)?;
            if signature != *b"PE\0\0" {
                return Err(reject());
            }
        }
        retained.push(file);
    }
    Ok(retained)
}

#[cfg(test)]
mod tests;
