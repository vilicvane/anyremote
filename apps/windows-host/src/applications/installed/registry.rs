//! Microsoft App Paths default values; REG_EXPAND_SZ uses the host environment.
//! The additional per-application `Path` environment entry is not applied.
use super::Scan;
use std::path::PathBuf;
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
        System::{Environment::ExpandEnvironmentStringsW, Registry::*},
    },
    core::{PCWSTR, PWSTR, w},
};

const APP_PATHS: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\App Paths");
struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: this is an owned RegOpenKeyEx handle, never a predefined root.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

pub(super) fn discover(scan: &mut Scan) {
    for (root, hive) in [(HKEY_CURRENT_USER, "hkcu"), (HKEY_LOCAL_MACHINE, "hklm")] {
        for (view, tag) in [(KEY_WOW64_64KEY, "native"), (KEY_WOW64_32KEY, "32")] {
            let mut key = HKEY::default();
            // SAFETY: constant read-only registry path, output owned on success.
            let status = unsafe { RegOpenKeyExW(root, APP_PATHS, None, KEY_READ | view, &mut key) };
            if status == ERROR_FILE_NOT_FOUND {
                continue;
            }
            if status != ERROR_SUCCESS {
                scan.incomplete = true;
                continue;
            }
            let key = Key(key);
            enumerate(scan, key.0, view, &format!("app-paths/{hive}/{tag}"));
        }
    }
}

fn enumerate(scan: &mut Scan, root: HKEY, view: REG_SAM_FLAGS, source: &str) {
    for index in 0.. {
        if !scan.step() {
            return;
        }
        let mut name = [0u16; 256];
        let mut length = name.len() as u32;
        // SAFETY: fixed buffer and count are correct; only subkey names are read.
        let status = unsafe {
            RegEnumKeyExW(
                root,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            return;
        }
        if status != ERROR_SUCCESS {
            scan.incomplete = true;
            return;
        }
        let Ok(label) = String::from_utf16(&name[..length as usize]) else {
            continue;
        };
        if !label.to_ascii_lowercase().ends_with(".exe") {
            continue;
        }
        let mut key = HKEY::default();
        // SAFETY: RegEnumKeyEx initialized the terminated name within the buffer.
        if unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(name.as_ptr()),
                None,
                KEY_QUERY_VALUE | view,
                &mut key,
            )
        } != ERROR_SUCCESS
        {
            scan.incomplete = true;
            continue;
        }
        let key = Key(key);
        let Some(value) = default_value(key.0) else {
            continue;
        };
        // A single balanced pair may quote the whole path; arguments are never split.
        let value = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&value);
        scan.add(
            &format!("{source}/{}", label.to_lowercase()),
            label.trim_end_matches(".exe").to_owned(),
            PathBuf::from(value),
            None,
        );
    }
}

fn default_value(key: HKEY) -> Option<String> {
    let mut data = vec![0u16; 32768];
    let mut bytes = (data.len() * 2) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    // SAFETY: aligned allocation and byte size match; no registry write/expansion.
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR::null(),
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS
        || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
        || bytes < 2
        || !bytes.is_multiple_of(2)
    {
        return None;
    }
    let count = bytes as usize / 2;
    if data[count - 1] != 0 || data[..count - 1].contains(&0) {
        return None;
    }
    if kind == REG_EXPAND_SZ {
        let mut expanded = vec![0u16; 32768];
        // SAFETY: checked terminated input and fixed output buffer. Expansion
        // reads only the current host environment, not an application override.
        let count = unsafe { ExpandEnvironmentStringsW(PCWSTR(data.as_ptr()), Some(&mut expanded)) }
            as usize;
        if count == 0 || count > expanded.len() || expanded[count - 1] != 0 {
            return None;
        }
        String::from_utf16(&expanded[..count - 1]).ok()
    } else {
        String::from_utf16(&data[..count - 1]).ok()
    }
}

#[cfg(test)]
pub(super) fn discover_test_key(scan: &mut Scan, key: HKEY) {
    enumerate(scan, key, REG_SAM_FLAGS(0), "test-app-paths");
}
