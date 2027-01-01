//! Read ordinary local .lnk metadata through Microsoft's fixed ShellLink class.
//! No Resolve, ShellExecute, association handler, target launch or argument parse.
use super::{Scan, environment, local};
use std::{
    io::Read,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Globalization::{CP_ACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar},
        System::{Com::*, Memory::LocalSize},
        UI::Shell::*,
    },
    core::{GUID, Interface, PCWSTR},
};

const MAX_LINK: u64 = 256 * 1024;
const MAX_DEPTH: usize = 8;
const ENVIRONMENT_TARGET: u32 = 0x100 | 0x200 | 0x02000000;

struct Apartment;
impl Apartment {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: discovery runs on its own fresh thread, balanced by Drop.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: same discovery thread, after all ShellLink objects are dropped.
        unsafe {
            CoUninitialize();
        }
    }
}

pub(super) fn discover(scan: &mut Scan) {
    let Ok(_apartment) = Apartment::new() else {
        scan.incomplete = true;
        return;
    };
    for (id, source) in [
        (FOLDERID_Programs, "start-menu/user"),
        (FOLDERID_CommonPrograms, "start-menu/common"),
    ] {
        let Some(root) = known_folder(&id) else {
            scan.incomplete = true;
            continue;
        };
        walk(scan, &root, &root, source, 0);
    }
}

pub(super) fn known_start_menu_dirs() -> [Option<PathBuf>; 2] {
    [
        known_folder(&FOLDERID_Programs),
        known_folder(&FOLDERID_CommonPrograms),
    ]
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: fixed known-folder identifiers, no creation or target resolution.
    let path = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None) }.ok()?;
    // SAFETY: API owns a terminated UTF-16 string; always free its allocation.
    let text = unsafe { path.to_string() }.ok();
    // SAFETY: SHGetKnownFolderPath uses the COM task allocator.
    unsafe {
        CoTaskMemFree(Some(path.0.cast()));
    }
    text.map(PathBuf::from)
}

fn walk(scan: &mut Scan, root: &Path, directory: &Path, source: &str, depth: usize) {
    if !scan.step() {
        return;
    }
    let Some(_pins) = local::retain(directory, true, false) else {
        scan.incomplete = true;
        return;
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        scan.incomplete = true;
        return;
    };
    // Per-directory sorting makes a bounded snapshot repeatable for unchanged
    // metadata. Every visited entry, including unsupported files, spends work.
    let mut paths = Vec::new();
    for entry in entries {
        if !scan.step() {
            break;
        }
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(_) => scan.incomplete = true,
        }
    }
    paths.sort();
    for path in paths {
        if !scan.step() {
            return;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            scan.incomplete = true;
            continue;
        };
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes()
            & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
            != 0
        {
            continue;
        }
        if metadata.is_dir() {
            if depth >= MAX_DEPTH {
                scan.incomplete = true;
                continue;
            }
            walk(scan, root, &path, source, depth + 1);
        } else if path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("lnk"))
            && let Some((executable, directory)) = read_link(&path)
        {
            let Some(label) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_lowercase();
            scan.add(
                &format!("{source}/{relative}"),
                label.to_owned(),
                executable,
                directory,
            );
        }
    }
}

fn read_link(path: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let mut pins = local::retain(path, false, true)?;
    let file = pins.last_mut()?;
    if !(76..=MAX_LINK).contains(&file.metadata().ok()?.len()) {
        return None;
    }
    let mut header = [0u8; 76];
    file.read_exact(&mut header).ok()?;
    if u32::from_le_bytes(header[..4].try_into().ok()?) != 76
        || header[4..20] != [1, 20, 2, 0, 0, 0, 0, 0, 192, 0, 0, 0, 0, 0, 0, 70]
    {
        return None;
    }
    let flags = u32::from_le_bytes(header[20..24].try_into().ok()?);
    // MSI/Darwin, alternate-user/elevation and shim activation remain unsupported.
    if flags & (0x1000 | 0x2000 | 0x20000) != 0 {
        return None;
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: only the fixed Microsoft ShellLink metadata object is instantiated;
    // no link-supplied CLSID, shell namespace binding or Resolve call is used.
    let link: IShellLinkW =
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.ok()?;
    let persist: IPersistFile = link.cast().ok()?;
    // SAFETY: pinned regular local .lnk, read-only. No target is opened/launched.
    unsafe { persist.Load(PCWSTR(wide.as_ptr()), STGM_READ) }.ok()?;
    let mut arguments = vec![0u16; 32768];
    // SAFETY: bounded mutable output; any nonempty prefix rejects the entire link.
    unsafe { link.GetArguments(&mut arguments) }.ok()?;
    if arguments[0] != 0 {
        return None;
    }
    let target = if flags & ENVIRONMENT_TARGET != 0 {
        // DisableLinkPathTracking expressly ignores EnvironmentVariableDataBlock;
        // combining it with this supported environment-target profile is ambiguous.
        if flags & 0x00100000 != 0 {
            return None;
        }
        let target = environment_target(&link)?;
        if target.is_empty() {
            return None;
        }
        environment::expand(&target)?
    } else {
        let mut target = vec![0u16; 32768];
        // SAFETY: bounded RAWPATH query, no resolution or WIN32_FIND_DATA needed.
        unsafe { link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32) }.ok()?;
        terminated(&target)?
    };
    let target = PathBuf::from(target);
    if !local::lexical(&target)
        || !target
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let mut directory = vec![0u16; 32768];
    // SAFETY: read-only metadata query into bounded caller-owned storage.
    unsafe { link.GetWorkingDirectory(&mut directory) }.ok()?;
    let directory = environment::expand(&terminated(&directory)?)?;
    let directory = (!directory.is_empty()).then(|| PathBuf::from(directory));
    if directory.as_ref().is_some_and(|p| !local::lexical(p)) {
        return None;
    }
    Some((target, directory))
}

fn terminated(units: &[u16]) -> Option<String> {
    String::from_utf16(&units[..units.iter().position(|c| *c == 0)?]).ok()
}

fn environment_target(link: &IShellLinkW) -> Option<String> {
    struct Block(HLOCAL);
    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: CopyDataBlock transfers this LocalAlloc allocation to us.
            let _ = unsafe { LocalFree(Some(self.0)) };
        }
    }
    let data: IShellLinkDataList = link.cast().ok()?;
    let mut pointer = std::ptr::null_mut();
    // SAFETY: copies the actual target block, never the icon's similarly shaped
    // block. Microsoft specifies LocalFree ownership for a successful copy.
    unsafe { data.CopyDataBlock(EXP_SZ_LINK_SIG, &mut pointer) }.ok()?;
    if pointer.is_null() {
        return None;
    }
    let owned = Block(HLOCAL(pointer));
    // SAFETY: the owned allocation is live. Check allocation length before any
    // read; a malformed copied block must not drive a variable-size dereference.
    if unsafe { LocalSize(owned.0) } < size_of::<EXP_SZ_LINK>() {
        return None;
    }
    // SAFETY: the fixed size fits the allocation. The SDK declares this packed.
    let block = unsafe { pointer.cast::<EXP_SZ_LINK>().read_unaligned() };
    if block.cbSize != size_of::<EXP_SZ_LINK>() as u32 || block.dwSignature != EXP_SZ_LINK_SIG {
        return None;
    }
    let unicode = block.swzTarget;
    if unicode[0] != 0 {
        return terminated(&unicode);
    }
    // MS-SHLLINK permits ANSI-only blocks. Decode using the actual system code
    // page, never UTF-8 guessing, and reject invalid/unbounded byte strings.
    let ansi = block.szTarget;
    let length = ansi.iter().position(|c| *c == 0)?;
    if length == 0 {
        return None;
    }
    let bytes: Vec<u8> = ansi[..length].iter().map(|c| *c as u8).collect();
    let mut wide = [0u16; 260];
    // SAFETY: bounded source bytes and fixed writable destination are independent.
    let count =
        unsafe { MultiByteToWideChar(CP_ACP, MB_ERR_INVALID_CHARS, &bytes, Some(&mut wide)) };
    if count <= 0 {
        return None;
    }
    String::from_utf16(&wide[..count as usize]).ok()
}

#[cfg(test)]
pub(super) fn discover_test_directory(scan: &mut Scan, path: &Path) {
    let _apartment = Apartment::new().unwrap();
    walk(scan, path, path, "test-start-menu", 0);
}

#[cfg(test)]
pub(super) fn read_test_link(path: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let _apartment = Apartment::new().unwrap();
    read_link(path)
}
