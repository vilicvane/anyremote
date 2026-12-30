//! Presentation-only application identity resolution for local processes and windows.
//!
//! Resolves packaged AppUserModelIds (`FOLDERID_AppsFolder` display names), UWP
//! `ApplicationFrameWindow` hosted `CoreWindow` processes, and Win32 PE version
//! descriptions (`FileDescription` / `ProductName`). Results carry no authority.

use crate::native::ProcessLease;
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, FILETIME, HANDLE, HWND},
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID,
            FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
            Packaging::Appx::GetApplicationUserModelId,
        },
        System::{
            Com::CoTaskMemFree,
            Threading::{GetProcessTimes, PROCESS_NAME_WIN32, QueryFullProcessImageNameW},
        },
        UI::{
            Shell::{
                FOLDERID_AppsFolder, IShellItem, KF_FLAG_DONT_VERIFY,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                SHCreateItemInKnownFolder, SIGDN_NORMALDISPLAY,
            },
            WindowsAndMessaging::{FindWindowExW, GetClassNameW, GetWindowThreadProcessId},
        },
    },
    core::{PCWSTR, PWSTR, w},
};

const MAX_APP_NAME_BYTES: usize = 256;
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_VERSION_INFO_BYTES: u32 = 2 * 1024 * 1024;
const WINDOW_AUMID_PRESENT_TTL: Duration = Duration::from_secs(60);
const WINDOW_AUMID_ABSENT_TTL: Duration = Duration::from_secs(30);

/// If `hwnd` is a Windows `ApplicationFrameWindow` hosting a UWP `CoreWindow`,
/// returns the hosted UWP application's process ID; otherwise returns `window_pid`.
pub(crate) fn hosted_uwp_pid(hwnd: HWND, window_pid: u32) -> u32 {
    let mut class = [0u16; 64];

    // SAFETY: read-only class-name query into bounded stack buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    if len <= 0 {
        return window_pid;
    }

    if !String::from_utf16_lossy(&class[..len as usize]).eq("ApplicationFrameWindow") {
        return window_pid;
    }

    // SAFETY: read-only child lookup for the standard UWP CoreWindow class.
    let Ok(core) =
        (unsafe { FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), None) })
    else {
        return window_pid;
    };
    if core.0.is_null() {
        return window_pid;
    }

    let mut hosted_pid = 0u32;

    // SAFETY: queries only the numeric owning PID of the child HWND.
    unsafe {
        GetWindowThreadProcessId(core, Some(&mut hosted_pid));
    }

    if hosted_pid != 0 {
        hosted_pid
    } else {
        window_pid
    }
}

/// Validates syntactic form of a packaged MSIX/AppX `AppUserModelId`
/// (`<PackageName>_<13-char-publisher-id>!<ApplicationId>`).
pub(crate) fn is_packaged_aumid(aumid: &str) -> bool {
    if aumid.len() < 16 || aumid.len() > 256 || aumid.chars().any(char::is_control) {
        return false;
    }

    let Some((family, app_id)) = aumid.split_once('!') else {
        return false;
    };
    if app_id.is_empty() || app_id.contains('!') {
        return false;
    }

    let Some((package_name, publisher_id)) = family.rsplit_once('_') else {
        return false;
    };

    !package_name.is_empty()
        && publisher_id.len() == 13
        && publisher_id.bytes().all(|b| b.is_ascii_alphanumeric())
        && package_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub(crate) fn process_aumid(process: HANDLE) -> Option<String> {
    let mut buffer = [0u16; 256];
    let mut length = buffer.len() as u32;

    // SAFETY: process handle has query-limited access and buffer/length match.
    let status = unsafe {
        GetApplicationUserModelId(process, &mut length, Some(PWSTR(buffer.as_mut_ptr())))
    };
    if status != ERROR_SUCCESS || length == 0 || (length as usize) > buffer.len() {
        return None;
    }

    let end = buffer[..length as usize]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(length as usize);
    let aumid = String::from_utf16(&buffer[..end]).ok()?;
    is_packaged_aumid(&aumid).then_some(aumid)
}

pub(crate) fn apps_folder_display_name(aumid: &str) -> Option<String> {
    if aumid.is_empty() || aumid.contains('\0') {
        return None;
    }

    let wide: Vec<u16> = aumid.encode_utf16().chain(Some(0)).collect();

    // SAFETY: read-only Shell item lookup in FOLDERID_AppsFolder without verification or launch.
    let item: IShellItem = unsafe {
        SHCreateItemInKnownFolder(
            &FOLDERID_AppsFolder,
            KF_FLAG_DONT_VERIFY,
            PCWSTR(wide.as_ptr()),
        )
    }
    .ok()?;

    // SAFETY: GetDisplayName returns a COM task-allocated UTF-16 string freed below.
    let raw = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }.ok()?;

    // SAFETY: raw is a valid NUL-terminated UTF-16 allocation until CoTaskMemFree.
    let text = unsafe { raw.to_string() }.ok();

    // SAFETY: balances the COM allocation from GetDisplayName.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }

    text.and_then(|value| sanitize_app_name(&value))
}

pub(crate) fn process_image_path(process: HANDLE) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let mut length = (buffer.len() - 1) as u32;

    // SAFETY: retained process handle with bounded writable UTF-16 output buffer.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }
    .ok()?;

    if length == 0 || (length as usize) >= buffer.len() {
        return None;
    }

    String::from_utf16(&buffer[..length as usize])
        .ok()
        .map(PathBuf::from)
}

pub(crate) fn process_creation_time(process: HANDLE) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();

    // SAFETY: read-only process timing query into local FILETIME structs.
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;

    let value = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (value != 0).then_some(value)
}

pub(crate) fn executable_friendly_name(path: &Path) -> Option<String> {
    if let Some(description) = version_description(path) {
        return Some(description);
    }

    path.file_stem()
        .and_then(OsStr::to_str)
        .and_then(sanitize_app_name)
}

pub(crate) fn version_description(path: &Path) -> Option<String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if wide.len() <= 1 || wide[..wide.len() - 1].contains(&0) {
        return None;
    }

    let mut handle = 0u32;

    // SAFETY: read-only PE version resource size probe on terminated UTF-16 path.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle)) };
    if size == 0 || size > MAX_VERSION_INFO_BYTES {
        return None;
    }

    let mut data = vec![0u8; size as usize];

    // SAFETY: data has the exact byte count requested by GetFileVersionInfoSizeW.
    unsafe {
        GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            Some(0),
            size,
            data.as_mut_ptr().cast(),
        )
    }
    .ok()?;

    let mut pairs = Vec::with_capacity(6);
    let translation_query: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
    let mut ptr = std::ptr::null_mut();
    let mut bytes = 0u32;

    // SAFETY: queries a slice inside `data`, which outlives every read below.
    if unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(translation_query.as_ptr()),
            &mut ptr,
            &mut bytes,
        )
    }
    .as_bool()
        && !ptr.is_null()
        && bytes >= 4
    {
        let count = (bytes as usize / 4).min(8);

        // SAFETY: ptr points within `data` for `bytes` bytes; read_unaligned avoids alignment assumptions.
        let raw_bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), count * 4) };
        for &[b0, b1, b2, b3] in raw_bytes.as_chunks::<4>().0 {
            let lang = u16::from_le_bytes([b0, b1]);
            let codepage = u16::from_le_bytes([b2, b3]);
            pairs.push((lang, codepage));
        }
    }

    for fallback in [(0x0409, 0x04B0), (0x0409, 0x04E4), (0x0000, 0x04B0)] {
        if !pairs.contains(&fallback) {
            pairs.push(fallback);
        }
    }

    for key in ["FileDescription", "ProductName"] {
        for &(lang, codepage) in &pairs {
            let subblock = format!("\\StringFileInfo\\{lang:04x}{codepage:04x}\\{key}\0");
            let subblock_wide: Vec<u16> = subblock.encode_utf16().collect();
            let mut value_ptr = std::ptr::null_mut();
            let mut chars = 0u32;

            // SAFETY: value_ptr points into `data` for up to `chars` UTF-16 code units.
            if !unsafe {
                VerQueryValueW(
                    data.as_ptr().cast(),
                    PCWSTR(subblock_wide.as_ptr()),
                    &mut value_ptr,
                    &mut chars,
                )
            }
            .as_bool()
                || value_ptr.is_null()
                || chars == 0
            {
                continue;
            }

            let max_units = (data.len() - (value_ptr as usize - data.as_ptr() as usize)) / 2;
            let count = (chars as usize).min(max_units);
            if count == 0 {
                continue;
            }

            // SAFETY: bounded within `data`; unaligned UTF-16 reads handle arbitrary PE resource offsets.
            let units: Vec<u16> = (0..count)
                .map(|index| unsafe { value_ptr.cast::<u16>().add(index).read_unaligned() })
                .take_while(|&unit| unit != 0)
                .collect();
            if let Ok(text) = String::from_utf16(&units)
                && let Some(clean) = sanitize_app_name(&text)
            {
                return Some(clean);
            }
        }
    }

    None
}

pub(crate) fn sanitize_app_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&ch| ch != '\0' && !ch.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.len() <= MAX_APP_NAME_BYTES {
        return Some(trimmed.to_owned());
    }

    let mut boundary = MAX_APP_NAME_BYTES;
    while boundary > 0 && !trimmed.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let truncated = trimmed[..boundary].trim();
    (!truncated.is_empty()).then(|| truncated.to_owned())
}

/// Reads an explicit per-window `PKEY_AppUserModel_ID` if the source window
/// declared one (for example browser profiles, PWAs, or multi-identity apps).
pub(crate) fn window_explicit_aumid(hwnd: HWND) -> Option<String> {
    // SAFETY: read-only Shell property query for an existing top-level HWND.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.ok()?;
    // SAFETY: store is valid and PKEY_AppUserModel_ID is a static property key.
    let value = unsafe { store.GetValue(&PKEY_AppUserModel_ID) }.ok()?;
    if value.is_empty() {
        return None;
    }
    let text = value.to_string();
    let trimmed = text.trim();
    (!trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(char::is_control))
        .then(|| trimmed.to_owned())
}

/// Computes a compact, opaque taskbar grouping token matching Windows' native
/// grouping priority: explicit window AUMID > packaged process AUMID > canonical
/// executable path. Uses the same namespace for explicit window and process
/// AUMIDs so windows with matching AppUserModelIDs always group together.
pub(crate) fn taskbar_group_id(
    window_aumid: Option<&str>,
    process_aumid: Option<&str>,
    image_path: Option<&Path>,
) -> Option<String> {
    let (kind, raw) = if let Some(aumid) = window_aumid.filter(|s| !s.trim().is_empty()) {
        ("aumid", aumid.trim().to_lowercase())
    } else if let Some(aumid) = process_aumid.filter(|s| !s.trim().is_empty()) {
        ("aumid", aumid.trim().to_lowercase())
    } else {
        let path = image_path
            .and_then(|p| p.to_str())
            .filter(|s| !s.trim().is_empty())?;
        let normalized = path
            .trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(path.trim())
            .to_lowercase();
        ("exe", normalized)
    };
    let mut hash = Sha256::new();
    hash.update(kind.as_bytes());
    hash.update(b":");
    hash.update(raw.as_bytes());
    let digest = hash.finalize();
    let mut hex = String::with_capacity(4 + 32);
    hex.push_str("grp-");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

#[derive(Clone, Default)]
struct CachedProcessIdentity {
    app_name: Option<String>,
    process_aumid: Option<String>,
    image_path: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub(crate) struct ResolvedIdentity {
    pub app_name: Option<String>,
    pub app_group_id: Option<String>,
}

#[derive(Default)]
pub(crate) struct AppNameCache {
    entries: HashMap<(u32, u64), CachedProcessIdentity>,
    /// Cached per-window explicit `PKEY_AppUserModel_ID` keyed by strong
    /// `(window_id, hwnd)` so repeated `Catalog::observe` calls avoid running
    /// synchronous Shell COM `SHGetPropertyStoreForWindow` on every desktop
    /// window on every WinEvent.
    window_aumids: HashMap<(u64, usize), (Option<String>, Instant)>,
    /// Cached `FOLDERID_AppsFolder` display names for packaged AUMIDs observed
    /// on `ApplicationFrameWindow` before `CoreWindow` attaches.
    aumid_names: HashMap<String, Option<String>>,
}

impl AppNameCache {
    fn resolve_window_aumid(&mut self, target: &TrackedWindow) -> Option<String> {
        let key = (target.id().value(), target.hwnd().0 as usize);
        let now = Instant::now();
        if let Some((cached, at)) = self.window_aumids.get(&key) {
            let ttl = if cached.is_some() {
                WINDOW_AUMID_PRESENT_TTL
            } else {
                WINDOW_AUMID_ABSENT_TTL
            };
            if now.saturating_duration_since(*at) < ttl {
                return cached.clone();
            }
        }
        let resolved = window_explicit_aumid(target.hwnd());
        if self.window_aumids.len() >= MAX_CACHE_ENTRIES {
            self.window_aumids.clear();
        }
        self.window_aumids.insert(key, (resolved.clone(), now));
        resolved
    }

    fn resolve_process(
        &mut self,
        target: &TrackedWindow,
        snapshot: &WindowSnapshot,
    ) -> Option<CachedProcessIdentity> {
        let effective_pid = hosted_uwp_pid(target.hwnd(), snapshot.pid);
        if effective_pid == snapshot.pid
            && let Some(start_time) = target.process_start_time()
            && let Some(cached) = self.entries.get(&(effective_pid, start_time))
        {
            return Some(cached.clone());
        }

        let lease = ProcessLease::open(effective_pid).ok()?;
        let start_time = if effective_pid == snapshot.pid {
            target
                .process_start_time()
                .or_else(|| process_creation_time(lease.handle()))?
        } else {
            process_creation_time(lease.handle())?
        };

        if let Some(cached) = self.entries.get(&(effective_pid, start_time)) {
            return Some(cached.clone());
        }

        let aumid = process_aumid(lease.handle());
        let image_path = process_image_path(lease.handle());
        let app_name = aumid
            .as_deref()
            .and_then(apps_folder_display_name)
            .or_else(|| image_path.as_deref().and_then(executable_friendly_name));

        let resolved = CachedProcessIdentity {
            app_name,
            process_aumid: aumid,
            image_path,
        };

        if self.entries.len() >= MAX_CACHE_ENTRIES {
            self.entries.clear();
        }
        self.entries
            .insert((effective_pid, start_time), resolved.clone());
        Some(resolved)
    }

    fn resolve_packaged_aumid_name(&mut self, aumid: &str) -> Option<String> {
        if let Some(cached) = self.aumid_names.get(aumid) {
            return cached.clone();
        }
        let resolved = apps_folder_display_name(aumid);
        if self.aumid_names.len() >= MAX_CACHE_ENTRIES {
            self.aumid_names.clear();
        }
        self.aumid_names.insert(aumid.to_owned(), resolved.clone());
        resolved
    }

    pub(crate) fn resolve_identity(
        &mut self,
        target: &TrackedWindow,
        snapshot: &WindowSnapshot,
    ) -> ResolvedIdentity {
        let window_aumid = self.resolve_window_aumid(target);
        let process = self.resolve_process(target, snapshot);
        let app_group_id = taskbar_group_id(
            window_aumid.as_deref(),
            process.as_ref().and_then(|p| p.process_aumid.as_deref()),
            process.as_ref().and_then(|p| p.image_path.as_deref()),
        );
        // UWP ApplicationFrameWindow exposes its packaged AUMID on creation
        // before CoreWindow attaches. Prefer its real AppsFolder display name
        // over "Application Frame Host".
        let packaged_window_name = if process
            .as_ref()
            .and_then(|p| p.process_aumid.as_ref())
            .is_none()
        {
            window_aumid
                .as_deref()
                .filter(|id| is_packaged_aumid(id))
                .and_then(|id| self.resolve_packaged_aumid_name(id))
        } else {
            None
        };
        ResolvedIdentity {
            app_name: packaged_window_name.or_else(|| process.and_then(|p| p.app_name)),
            app_group_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_aumid_validation_accepts_msix_and_rejects_classic_or_malformed_ids() {
        assert!(is_packaged_aumid(
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"
        ));
        assert!(is_packaged_aumid(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
        ));
        assert!(!is_packaged_aumid("Microsoft.VisualStudioCode"));
        assert!(!is_packaged_aumid("Microsoft.Windows.Explorer"));
        assert!(!is_packaged_aumid(
            "{6D809377-6AF0-444B-8957-A3773F02200E}\\7-Zip\\7zFM.exe"
        ));
        assert!(!is_packaged_aumid("Short_123!App"));
        assert!(!is_packaged_aumid("Bad/Name_8wekyb3d8bbwe!App"));
        assert!(!is_packaged_aumid("Microsoft.Paint_8wekyb3d8bbwe!"));
    }

    #[test]
    fn reads_friendly_description_from_system_executable() {
        let system_root = std::env::var_os("SystemRoot").unwrap();
        let explorer = PathBuf::from(system_root).join("explorer.exe");
        let name = executable_friendly_name(&explorer).expect("explorer description");
        assert!(!name.is_empty() && name.len() <= MAX_APP_NAME_BYTES);
    }

    #[test]
    fn sanitize_app_name_truncates_on_utf8_char_boundaries() {
        let long = "终端应用名称".repeat(30);
        let clean = sanitize_app_name(&long).unwrap();
        assert!(clean.len() <= MAX_APP_NAME_BYTES);
        assert!(!clean.is_empty());
        assert_eq!(sanitize_app_name("  \0 \t "), None);
    }

    #[test]
    fn taskbar_group_id_matches_windows_native_grouping_rules() {
        let notepad_aumid = "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App";
        let from_window = taskbar_group_id(Some(notepad_aumid), None, None).unwrap();
        let from_process = taskbar_group_id(
            None,
            Some("microsoft.windowsnotepad_8wekyb3d8bbwe!app"),
            None,
        )
        .unwrap();
        assert_eq!(from_window, from_process);
        assert!(from_window.starts_with("grp-"));
        assert_eq!(from_window.len(), 36);

        let edge_p1 = taskbar_group_id(
            Some("MSEdge.UserData.Profile1"),
            None,
            Some(Path::new(
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            )),
        )
        .unwrap();
        let edge_p2 = taskbar_group_id(
            Some("MSEdge.UserData.Profile2"),
            None,
            Some(Path::new(
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            )),
        )
        .unwrap();
        assert_ne!(edge_p1, edge_p2);

        let exe_a =
            taskbar_group_id(None, None, Some(Path::new(r"C:\Windows\explorer.exe"))).unwrap();
        let exe_b =
            taskbar_group_id(None, None, Some(Path::new(r"\\?\c:\windows\Explorer.EXE"))).unwrap();
        assert_eq!(exe_a, exe_b);
        assert_eq!(taskbar_group_id(None, None, None), None);
    }
}
