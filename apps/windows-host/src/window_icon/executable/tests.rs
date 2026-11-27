//! Real PE resource extraction only. No HWND, target launch, UI or input.
use super::*;
use std::{
    fs::{File, OpenOptions},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::PathBuf,
};
use windows::Win32::{
    Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
    System::{
        Com::CoCreateGuid,
        LibraryLoader::{BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW},
    },
    UI::WindowsAndMessaging::{RT_GROUP_ICON, RT_ICON},
};
use windows::core::PCWSTR;

struct Files(PathBuf);
impl Files {
    fn new() -> Self {
        // Several fixtures can start on the same Windows clock tick.
        // SAFETY: the binding returns the newly generated GUID by value.
        let id = unsafe { CoCreateGuid() }.unwrap().to_u128();
        let path = std::env::temp_dir().join(format!("anyremote-icon-{id:032x}"));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn image(&self, name: &str, icon: bool) -> PathBuf {
        let path = self.0.join(name);
        std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
        let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: update only this fixture's never-executed private PE copy.
        // Removing its existing resources makes unavailable tests deterministic.
        unsafe {
            let update = BeginUpdateResourceW(PCWSTR(wide.as_ptr()), true).unwrap();
            if icon {
                let bitmap = icon_dib();
                let mut group = Vec::new();
                for value in [0u16, 1, 1] {
                    group.extend(value.to_le_bytes());
                }
                group.extend([32, 32, 0, 0]);
                group.extend(1u16.to_le_bytes());
                group.extend(32u16.to_le_bytes());
                group.extend((bitmap.len() as u32).to_le_bytes());
                group.extend(1u16.to_le_bytes());
                let name = PCWSTR(std::ptr::without_provenance(1)); // MAKEINTRESOURCE(1)
                UpdateResourceW(
                    update,
                    RT_ICON,
                    name,
                    0,
                    Some(bitmap.as_ptr().cast()),
                    bitmap.len() as u32,
                )
                .unwrap();
                UpdateResourceW(
                    update,
                    RT_GROUP_ICON,
                    name,
                    0,
                    Some(group.as_ptr().cast()),
                    group.len() as u32,
                )
                .unwrap();
            }
            EndUpdateResourceW(update, false).unwrap();
        }
        path
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        // Only files created in the unique fixture directory; no reparse traversal.
        for item in std::fs::read_dir(&self.0).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
        std::fs::remove_dir(&self.0).unwrap();
    }
}

fn icon_dib() -> Vec<u8> {
    let mut bytes = vec![0u8; 40];
    bytes[..4].copy_from_slice(&40u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&32i32.to_le_bytes());
    bytes[8..12].copy_from_slice(&64i32.to_le_bytes()); // XOR + AND heights
    bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&32u16.to_le_bytes());
    for y in 0..32 {
        for _ in 0..32 {
            bytes.extend(if y < 16 {
                [0, 0, 255, 255]
            } else {
                [0, 255, 0, 255]
            });
        }
    }
    bytes.extend([0; 128]); // transparent-mask bits all clear
    bytes
}

#[test]
fn configured_pe_resource_returns_real_top_down_pixels_and_bounded_sizes() {
    let files = Files::new();
    let path = files.image("configured.exe", true);
    for edge in [16, 32, 48, MAX_EDGE] {
        let icon = resource_pixels(&path, edge)
            .unwrap_or_else(|error| panic!("configured {edge}px icon: {error:#}"));
        assert_eq!(
            (icon.width, icon.height, icon.rgba.len()),
            (edge, edge, (edge * edge * 4) as usize)
        );
        let pixel = |x: u32, y: u32| &icon.rgba[((y * edge + x) * 4) as usize..][..4];
        // SHDefExtractIcon upsizing itself quantizes saturated color/alpha by one.
        // Native GetIconInfo proved this precedes our straight-RGBA conversion.
        let top = pixel(edge / 2, edge / 4);
        let bottom = pixel(edge / 2, edge * 3 / 4);
        assert_eq!([top[0], top[2], bottom[1], bottom[2]], [0; 4]);
        let minimum = if edge <= 32 { 255 } else { 254 };
        assert!(
            [top[1], top[3], bottom[0], bottom[3]]
                .iter()
                .all(|v| *v >= minimum)
        );
    }
    assert!(read_executable(&path, 0).is_err());
    assert!(read_executable(&path, MAX_EDGE + 1).is_err());
    // The scope/bytes remain readable after the extraction's temporary pins drop.
    OpenOptions::new().write(true).open(path).unwrap();
}

#[test]
fn absent_malformed_locked_and_oversized_images_never_get_synthetic_icons() {
    let files = Files::new();
    let plain = files.image("no-resource.exe", false);
    assert!(read_executable(&plain, 48).unwrap().is_none());
    let missing = files.0.join("missing.exe");
    assert!(read_executable(&missing, 48).unwrap().is_none());
    let invalid = files.0.join("malformed.exe");
    std::fs::write(&invalid, vec![0u8; 128]).unwrap();
    assert!(read_executable(&invalid, 48).unwrap().is_none());
    let oversized = File::create(&invalid).unwrap();
    oversized.set_len(MAX_IMAGE_BYTES + 1).unwrap();
    drop(oversized);
    assert!(read_executable(&invalid, 48).unwrap().is_none());
    let good = files.image("locked.exe", true);
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&good)
        .unwrap();
    assert!(read_executable(&good, 48).unwrap().is_none());
    drop(lock);
    assert!(read_executable(&good, 48).unwrap().is_some());
}

#[test]
fn file_scope_rejects_commands_shortcuts_streams_and_nonlocal_paths() {
    for path in [
        "program.exe",
        r"C:program.exe",
        r"\program.exe",
        r"C:\program.lnk",
        r"C:\program.dll",
        r"C:\program.exe:stream",
        r"C:\program.exe --flag",
        r"C:\program.exe.",
        r"C:\program.exe ",
        r"C:\sub\..\program.exe",
        r"\\server\share\program.exe",
        r"\\?\UNC\server\share\program.exe",
        r"\\?\C:\program.exe",
        r"\\.\C:\program.exe",
        "C:\\bad\0.exe",
    ] {
        assert!(Image::open(Path::new(path)).is_err(), "{path:?}");
        assert!(
            read_executable(Path::new(path), 32).unwrap().is_none(),
            "{path:?}"
        );
    }
}

#[test]
fn local_reparse_ancestor_is_not_followed_and_retained_file_cannot_be_replaced() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{Foundation::HANDLE, System::IO::DeviceIoControl};
    let files = Files::new();
    let path = files.image("configured.exe", true);
    let pins = Image::open(&path).unwrap();
    assert!(std::fs::rename(&path, files.0.join("replaced.exe")).is_err());
    assert!(OpenOptions::new().write(true).open(&path).is_err());
    drop(pins);
    let junction = files.0.join("redirect");
    std::fs::create_dir(&junction).unwrap();
    let directory = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&junction)
        .unwrap();
    let destination: Vec<u16> = format!("\\??\\{}", files.0.display())
        .encode_utf16()
        .collect();
    let mut data = Vec::new();
    data.extend(0xA0000003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
    data.extend(
        (8 + (destination.len() + 2) * 2)
            .try_into()
            .map(u16::to_le_bytes)
            .unwrap(),
    );
    data.extend(0u16.to_le_bytes());
    for value in [
        0u16,
        (destination.len() * 2) as u16,
        ((destination.len() + 1) * 2) as u16,
        0,
    ] {
        data.extend(value.to_le_bytes());
    }
    for value in destination.into_iter().chain([0, 0]) {
        data.extend(value.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: one new fixture directory receives a mount-point record targeting
    // only the same fixture directory. Neither endpoint is a user's directory.
    unsafe {
        DeviceIoControl(
            HANDLE(directory.as_raw_handle()),
            0x900A4, // FSCTL_SET_REPARSE_POINT
            Some(data.as_ptr().cast()),
            data.len() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
        .unwrap();
    }
    drop(directory);
    assert!(
        read_executable(&junction.join("configured.exe"), 32)
            .unwrap()
            .is_none()
    );
    std::fs::remove_dir(&junction).unwrap();
    assert!(read_executable(&path, 32).unwrap().is_some());
}
