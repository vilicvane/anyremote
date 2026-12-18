//! Packaged MSIX/AppX and shell entries from `FOLDERID_AppsFolder`.
//!
//! Only packaged `AppUserModelId` items (`<PackageFamilyName>!<AppId>`) and
//! `Microsoft.Windows.Explorer` are admitted here; classic `.lnk` and `App Paths`
//! executables remain handled by `shortcuts` and `registry`.

use super::Scan;
use std::path::PathBuf;
use windows::Win32::{
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    UI::Shell::{
        BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DONT_VERIFY,
        SHGetKnownFolderItem, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY,
    },
};

struct Apartment;

impl Apartment {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: discovery runs on its own dedicated thread, balanced by Drop.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: same discovery thread after all Shell COM objects have dropped.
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

    // SAFETY: read-only binding to the system's virtual AppsFolder namespace.
    let Ok(folder) = (unsafe {
        SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DONT_VERIFY, None)
    }) else {
        scan.incomplete = true;
        return;
    };

    // SAFETY: read-only item enumerator without executing or resolving links.
    let Ok(enumerator) =
        (unsafe { folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) })
    else {
        scan.incomplete = true;
        return;
    };

    let mut raw_items = Vec::new();
    loop {
        if !scan.step() {
            break;
        }

        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0u32;

        // SAFETY: single-element output slice matches `fetched`.
        let hr = unsafe { enumerator.Next(&mut batch, Some(&mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };

        let Some(parsing) = display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING) else {
            continue;
        };
        let Some(label) = display_name(&item, SIGDN_NORMALDISPLAY) else {
            continue;
        };
        raw_items.push((parsing, label));
    }

    // Sort deterministically by parsing identity so bounded scans remain repeatable.
    raw_items.sort_by(|a, b| a.0.cmp(&b.0));

    for (parsing, label) in raw_items {
        if !scan.step() {
            return;
        }
        if parsing.eq_ignore_ascii_case("Microsoft.Windows.Explorer") {
            if let Some(system_root) = std::env::var_os("SystemRoot") {
                scan.add(
                    "apps-folder/explorer",
                    label,
                    PathBuf::from(system_root).join("explorer.exe"),
                    None,
                );
            }
            continue;
        }

        if crate::app_identity::is_packaged_aumid(&parsing) {
            scan.add_packaged(
                &format!("apps-folder/{}", parsing.to_lowercase()),
                label,
                parsing,
            );
        }
    }
}

fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    // SAFETY: GetDisplayName returns a COM task-allocated UTF-16 string freed below.
    let raw = unsafe { item.GetDisplayName(kind) }.ok()?;

    // SAFETY: raw remains valid until CoTaskMemFree.
    let text = unsafe { raw.to_string() }.ok();

    // SAFETY: frees the COM allocation returned by GetDisplayName.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }

    text.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}
