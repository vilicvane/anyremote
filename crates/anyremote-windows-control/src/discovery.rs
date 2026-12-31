//! Bounded desktop enumeration, backed by the tracker's existing lifetime registry.

use crate::{Error, TrackedWindow, WindowSnapshot, WindowTracker, window::Shared};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_INVALID_WINDOW_HANDLE,
            GetLastError, HANDLE, HWND, LPARAM, SetLastError, WAIT_OBJECT_0, WIN32_ERROR,
        },
        System::{
            DataExchange::{GlobalDeleteAtom, GlobalGetAtomNameW},
            StationsAndDesktops::{EnumDesktopWindows, GetThreadDesktop, HDESK},
            Threading::{
                GetCurrentThreadId, OpenProcess, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
                WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, HRESULT, PCWSTR, PWSTR},
};

const LIMIT: usize = 4096;

/// One best-effort desktop observation, not an atomic native transaction.
pub struct DesktopSnapshot {
    /// Revision sampled before enumeration. Waiting after this value cannot
    /// swallow notifications that arrived while reading the desktop.
    pub revision: u64,
    /// Successfully tracked windows, ordered from highest to lowest in native z-order.
    pub windows: Vec<DiscoveredWindow>,
    /// Enumerated windows which could not be strongly tracked or read.
    pub unavailable: Vec<UnavailableWindow>,
}

/// Native facts about one top-level window. None determines APP membership.
pub struct DiscoveredWindow {
    /// The same strong lifetime returned by `WindowTracker::track`.
    pub target: TrackedWindow,
    /// Geometry, owner HWND, PID/TID, visibility and interaction state.
    pub snapshot: WindowSnapshot,
    /// Native `GA_ROOT` handle. Relationship handles are observations, not tokens.
    pub root: HWND,
    /// Native `GA_ROOTOWNER` handle; resolve it against strong discovered entries
    /// before authorizing another window. PID equality is not authorization.
    pub root_owner: HWND,
    /// Native standard style bits.
    pub style: WINDOW_STYLE,
    /// Native extended style bits, including tool-window/topmost/no-activate flags.
    pub extended_style: WINDOW_EX_STYLE,
    /// Native class name, read without calling application window procedures.
    pub class_name: String,
    /// Position in the observed desktop z-order, including unavailable entries.
    pub z_order: u32,
}

/// An explicit gap in desktop discovery, never a usable input/capture target.
#[derive(Debug)]
pub struct UnavailableWindow {
    /// Handle observed during enumeration; it may already have been destroyed.
    pub hwnd: HWND,
    /// Position in the observed desktop z-order.
    pub z_order: u32,
    /// Original access, identity or concurrent-observation failure.
    pub error: Error,
}

struct Enumeration {
    windows: Vec<HWND>,
    overflow: bool,
}

unsafe extern "system" fn collect(hwnd: HWND, parameter: LPARAM) -> BOOL {
    // SAFETY: EnumDesktopWindows synchronously borrows this Enumeration.
    let enumeration = unsafe { &mut *(parameter.0 as *mut Enumeration) };
    if enumeration.windows.len() == LIMIT {
        enumeration.overflow = true;
        return BOOL(0);
    }
    enumeration.windows.push(hwnd);
    BOOL(1)
}

fn enumerate(desktop: HDESK) -> Result<Vec<HWND>, Error> {
    let mut enumeration = Enumeration {
        windows: Vec::new(),
        overflow: false,
    };
    // SAFETY: Callback state stays live for the synchronous native call.
    let result = unsafe {
        SetLastError(WIN32_ERROR(0));
        EnumDesktopWindows(
            Some(desktop),
            Some(collect),
            LPARAM((&mut enumeration as *mut Enumeration) as isize),
        )
    };
    if enumeration.overflow {
        return Err(Error::DiscoveryLimit);
    }
    // A valid empty desktop reports FALSE without setting an error on current
    // Windows. Clearing last-error above distinguishes this from access failure.
    if enumeration.windows.is_empty() && result.as_ref().is_err_and(|error| error.code().0 == 0) {
        return Ok(Vec::new());
    }
    result.map_err(|error| Error::native("enumerate discovered desktop", error))?;
    Ok(enumeration.windows)
}

// EnumDesktopWindows does not document ordering. Read the actual sibling chain,
// bounded by the enumerated set, and reject a cycle/change instead of guessing.
fn ordered(windows: Vec<HWND>) -> Result<Vec<HWND>, Error> {
    let Some(first) = windows.first() else {
        return Ok(windows);
    };
    let members: HashSet<_> = windows.iter().map(|hwnd| hwnd.0 as usize).collect();
    // SAFETY: This queries a handle from the original desktop without activating it.
    let first = unsafe { GetWindow(*first, GW_HWNDFIRST) }.map_err(|_| Error::StateChanged)?;
    order_chain(first.0 as usize, &members, |hwnd| {
        // SAFETY: GetWindow supports stale handles; inconsistent results are rejected.
        unsafe { GetWindow(HWND(hwnd as *mut _), GW_HWNDNEXT) }
            .ok()
            .map(|h| h.0 as usize)
    })
    .map(|order| order.into_iter().map(|hwnd| HWND(hwnd as *mut _)).collect())
}

fn order_chain(
    first: usize,
    members: &HashSet<usize>,
    mut next: impl FnMut(usize) -> Option<usize>,
) -> Result<Vec<usize>, Error> {
    let mut ordered = Vec::with_capacity(members.len());
    let mut seen = HashSet::with_capacity(members.len());
    let mut current = Some(first);
    while let Some(hwnd) = current {
        if !members.contains(&hwnd) || !seen.insert(hwnd) {
            return Err(Error::StateChanged);
        }
        ordered.push(hwnd);
        current = next(hwnd);
    }
    if ordered.len() != members.len() {
        return Err(Error::StateChanged);
    }
    Ok(ordered)
}

/// Enumerate direct top-level windows of the calling thread's desktop across
/// all Win32 Z-order bands (including immersive/system-broker bands omitted by
/// `EnumDesktopWindows`) in native front-to-back Z-order.
pub(crate) fn enumerate_all_bands() -> Result<Vec<HWND>, Error> {
    // SAFETY: GetDesktopWindow returns the thread desktop's #32769 root window.
    let desktop_root = unsafe { GetDesktopWindow() };
    if desktop_root.0.is_null() {
        return Err(Error::StateChanged);
    }

    // SAFETY: GetThreadDesktop returns the non-owning HDESK of the calling thread.
    let thread_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .map_err(|error| Error::native("query thread desktop", error))?;

    // Capture an atomic kernel baseline BEFORE walking `FindWindowExW`. Any
    // standard top-level window present in this baseline that is still a live
    // direct desktop child after the walk MUST have been visited; otherwise a
    // concurrent Z-order mutation truncated or skipped part of the chain.
    let baseline = enumerate(thread_desktop)?;

    let ordered = enumerate_band_chain(
        |previous| {
            // SAFETY: FindWindowExW(None, prev, None, None) walks direct top-level
            // children of the calling thread's desktop in global Z-order without
            // sending messages to application window procedures.
            unsafe {
                SetLastError(WIN32_ERROR(0));
                FindWindowExW(None, previous, None, None)
            }
        },
        // SAFETY: Read-only parent query against the thread's desktop root.
        |hwnd| unsafe { GetAncestor(hwnd, GA_PARENT) == desktop_root },
        // SAFETY: IsWindow tolerates destroyed handles; GetAncestor is read-only.
        |prev| unsafe {
            IsWindow(Some(prev)).as_bool() && GetAncestor(prev, GA_PARENT) == desktop_root
        },
    )?;

    verify_band_completeness(&ordered, &baseline, |hwnd| {
        // SAFETY: IsWindow tolerates destroyed handles; GetAncestor is read-only.
        unsafe { IsWindow(Some(hwnd)).as_bool() && GetAncestor(hwnd, GA_PARENT) == desktop_root }
    })?;

    Ok(ordered)
}

fn verify_band_completeness(
    ordered: &[HWND],
    baseline: &[HWND],
    mut is_live_desktop_child: impl FnMut(HWND) -> bool,
) -> Result<(), Error> {
    let seen: HashSet<usize> = ordered.iter().map(|hwnd| hwnd.0 as usize).collect();

    for &hwnd in baseline {
        if !seen.contains(&(hwnd.0 as usize)) && is_live_desktop_child(hwnd) {
            return Err(Error::StateChanged);
        }
    }

    Ok(())
}

fn has_missing_live_retained<T>(
    retained: &HashMap<usize, T>,
    present: &HashSet<usize>,
    mut still_live_on_desktop: impl FnMut(&T) -> bool,
) -> bool {
    retained
        .iter()
        .any(|(key, target)| !present.contains(key) && still_live_on_desktop(target))
}

fn enumerate_band_chain(
    mut find_next: impl FnMut(Option<HWND>) -> windows::core::Result<HWND>,
    mut is_desktop_child: impl FnMut(HWND) -> bool,
    mut anchor_still_valid: impl FnMut(HWND) -> bool,
) -> Result<Vec<HWND>, Error> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut previous: Option<HWND> = None;
    loop {
        let next = find_next(previous);
        match next {
            Ok(hwnd) if !hwnd.0.is_null() => {
                if ordered.len() == LIMIT {
                    return Err(Error::DiscoveryLimit);
                }
                if !seen.insert(hwnd.0 as usize) {
                    return Err(Error::StateChanged);
                }
                if is_desktop_child(hwnd) {
                    ordered.push(hwnd);
                }
                previous = Some(hwnd);
            }
            _ => {
                let err = match next {
                    Err(err) => err,
                    Ok(_) => windows::core::Error::from_thread(),
                };
                // Concurrent destruction or reparenting of `previous` mid-scan causes
                // FindWindowExW to fail with ERROR_INVALID_WINDOW_HANDLE or stop early.
                if previous.is_some_and(|prev| {
                    err.code() == HRESULT::from_win32(ERROR_INVALID_WINDOW_HANDLE.0)
                        || !anchor_still_valid(prev)
                }) {
                    return Err(Error::StateChanged);
                }
                if err.code().0 != 0 {
                    return Err(Error::native("enumerate desktop z-order bands", err));
                }
                break;
            }
        }
    }
    Ok(ordered)
}

pub(crate) fn discover(
    tracker: &WindowTracker,
    shared: &Arc<Shared>,
    retained: &mut HashMap<usize, TrackedWindow>,
    inaccessible: &mut HashMap<usize, (u32, u32)>,
    visible_only: bool,
) -> Result<DesktopSnapshot, Error> {
    shared.check()?;
    let revision = tracker.revision();
    let on_thread_desktop = crate::window::same_thread_desktop(shared.desktop.0)?;
    let handles = match if on_thread_desktop {
        enumerate_all_bands()
    } else {
        ordered(enumerate(shared.desktop.0)?)
    } {
        Ok(handles) => handles,
        Err(error) => {
            // Guarantee a retry wake even when a reorder event has not arrived yet.
            shared.observe(0, false);
            return Err(error);
        }
    };
    let present: HashSet<_> = handles.iter().map(|hwnd| hwnd.0 as usize).collect();

    // Belt-and-suspenders guard covering immersive/topmost bands outside
    // `EnumDesktopWindows`: never retire a live retained `TrackedWindow` lease
    // (which would mint a brand-new WindowId on the next sweep) if it is still
    // valid on this desktop.
    if on_thread_desktop {
        // SAFETY: GetDesktopWindow returns the calling thread desktop's root.
        let desktop_root = unsafe { GetDesktopWindow() };
        if !desktop_root.0.is_null()
            && has_missing_live_retained(retained, &present, |target| {
                target.validate().is_ok()
                    // SAFETY: Read-only parent query on a validated HWND.
                    && unsafe { GetAncestor(target.hwnd(), GA_PARENT) == desktop_root }
            })
        {
            shared.observe(0, false);
            return Err(Error::StateChanged);
        }
    }

    retained.retain(|hwnd, _| present.contains(hwnd));
    inaccessible.retain(|hwnd, _| present.contains(hwnd));
    let tracked_keys: HashSet<usize> = if visible_only {
        shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_tracked_keys()
    } else {
        HashSet::new()
    };
    // Enter physical DPI context once for the entire discovery sweep instead of
    // toggling SetThreadDpiAwarenessContext twice per window.
    let _dpi = crate::window::enter_physical_dpi()?;
    let mut result = DesktopSnapshot {
        revision,
        windows: Vec::with_capacity(if visible_only {
            retained.len().max(64)
        } else {
            handles.len()
        }),
        unavailable: Vec::new(),
    };
    for (index, hwnd) in handles.into_iter().enumerate() {
        let z_order = index as u32;
        let key = hwnd.0 as usize;
        if visible_only
            && !retained.contains_key(&key)
            && !tracked_keys.contains(&key)
            // SAFETY: Read-only visibility flag query; invalid handles return FALSE.
            && !unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            continue;
        }
        if let Some(&(cached_pid, cached_tid)) = inaccessible.get(&key) {
            let mut pid = 0;
            // SAFETY: Querying a possibly stale HWND is supported; mismatch invalidates cache.
            let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid != 0 && tid != 0 && pid == cached_pid && tid == cached_tid {
                result.unavailable.push(UnavailableWindow {
                    hwnd,
                    z_order,
                    error: Error::native(
                        "cached inaccessible window",
                        windows::core::Error::from_hresult(ERROR_ACCESS_DENIED.to_hresult()),
                    ),
                });
                continue;
            }
            inaccessible.remove(&key);
        }
        let entry = (|| {
            let target = tracker.track_discovered(hwnd)?;
            let mut last_err = None;
            for attempt in 0..3 {
                match read(target.clone(), z_order) {
                    Ok(window) => {
                        retained.insert(key, target);
                        return Ok(window);
                    }
                    Err(Error::StaleTarget) => {
                        let fresh = tracker.track_discovered_fresh(hwnd)?;
                        let window = read(fresh.clone(), z_order)?;
                        retained.insert(key, fresh);
                        return Ok(window);
                    }
                    Err(Error::StateChanged) if attempt < 2 => {
                        // A rapidly animating popup (such as a browser tab hover
                        // card) can emit a WinEvent mid-read; retry immediately
                        // rather than failing the whole desktop discovery sweep.
                        last_err = Some(Error::StateChanged);
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(last_err.unwrap_or(Error::StateChanged))
        })();
        match entry {
            Ok(window) => result.windows.push(window),
            Err(error) => {
                if WindowTracker::is_access_denied_error(&error) {
                    let mut pid = 0;
                    // SAFETY: Read-only PID/TID lookup for negative-cache key validation.
                    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
                    if pid != 0 && tid != 0 {
                        inaccessible.insert(key, (pid, tid));
                    }
                }
                result.unavailable.push(UnavailableWindow {
                    hwnd,
                    z_order,
                    error,
                });
            }
        }
    }
    shared.check()?;
    Ok(result)
}

fn style(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> Result<u32, Error> {
    // SAFETY: Style queries do not call user code; zero can be a valid bitset.
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let value = GetWindowLongPtrW(hwnd, index);
        if value == 0 && GetLastError().0 != 0 {
            return Err(Error::native(
                "read discovered window style",
                windows::core::Error::from_thread(),
            ));
        }
        Ok(value as u32)
    }
}

fn read(target: TrackedWindow, z_order: u32) -> Result<DiscoveredWindow, Error> {
    let events_before = target.event_count();
    let hwnd = target.hwnd();
    let mut class = [0u16; 256];
    // SAFETY: The class buffer is valid. Ancestor/class queries do not send messages.
    let (root, root_owner, length) = unsafe {
        (
            GetAncestor(hwnd, GA_ROOT),
            GetAncestor(hwnd, GA_ROOTOWNER),
            GetClassNameW(hwnd, &mut class),
        )
    };
    if root.0.is_null() || root_owner.0.is_null() || length == 0 {
        target.validate()?;
        return Err(Error::native(
            "read discovered window metadata",
            windows::core::Error::from_thread(),
        ));
    }
    let style = WINDOW_STYLE(style(hwnd, GWL_STYLE)?);
    let extended_style = WINDOW_EX_STYLE(self::style(hwnd, GWL_EXSTYLE)?);
    let snapshot = target.snapshot_physical()?;
    if events_before != target.event_count() {
        return Err(Error::StateChanged);
    }
    Ok(DiscoveredWindow {
        target,
        snapshot,
        root,
        root_owner,
        style,
        extended_style,
        class_name: String::from_utf16_lossy(&class[..length as usize]),
        z_order,
    })
}

fn is_legacy_hex_suffix(suffix: &str) -> bool {
    suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

fn legacy_windows_control_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("AnyRemote.WindowsControl.")?;
    let (pid_str, tail) = rest.split_once('.')?;
    // New slot format uses `v2.<slot>`, which never parses as u32.
    let pid = pid_str.parse::<u32>().ok()?;
    // Legacy format was `<pid>.<unix_nanos>.<tracker_id>.<window_id>` (or `.capture.<id>`).
    if tail
        .bytes()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        Some(pid)
    } else {
        None
    }
}

fn is_anyremote_image_path(path: &str) -> bool {
    let file_name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    file_name.contains("anyremote")
}

fn is_legacy_owner_gone(pid: u32, current_pid: u32, cache: &mut HashMap<u32, bool>) -> bool {
    if pid == 0 || pid == current_pid {
        return false;
    }
    if let Some(&gone) = cache.get(&pid) {
        return gone;
    }
    // SAFETY: Query/synchronize-only check on a numeric PID from a legacy marker.
    let gone = unsafe {
        match OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        ) {
            Ok(handle) => {
                let gone = if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
                    true
                } else {
                    // Windows recycles numeric PIDs aggressively; if a recycled
                    // PID now belongs to an unrelated process (e.g. browser or
                    // conhost), the legacy AnyRemote owner is gone.
                    let mut buf = [0u16; 512];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(
                        handle,
                        PROCESS_NAME_FORMAT(0),
                        PWSTR(buf.as_mut_ptr()),
                        &mut len,
                    )
                    .is_ok()
                    {
                        let path = String::from_utf16_lossy(&buf[..len as usize]);
                        !is_anyremote_image_path(&path)
                    } else {
                        false
                    }
                };
                let _ = CloseHandle(handle);
                gone
            }
            Err(err) => err.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0),
        }
    };
    cache.insert(pid, gone);
    gone
}

fn legacy_text_request_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("Local\\AnyRemote.Text.")?;
    let (pid_str, tail) = rest.split_once('.')?;
    let pid = pid_str.parse::<u32>().ok()?;
    tail.starts_with('s').then_some(pid)
}

fn is_stale_legacy_marker(name: &str, current_pid: u32, cache: &mut HashMap<u32, bool>) -> bool {
    if let Some(pid) = legacy_windows_control_pid(name) {
        is_legacy_owner_gone(pid, current_pid, cache)
    } else if let Some(pid) = legacy_text_request_pid(name) {
        is_legacy_owner_gone(pid, current_pid, cache)
    } else if let Some(suffix) = name.strip_prefix("AnyRemote.CatalogThumbnail.") {
        is_legacy_hex_suffix(suffix)
    } else if let Some(suffix) = name.strip_prefix("AnyRemote.Text.Target.") {
        is_legacy_hex_suffix(suffix)
    } else {
        false
    }
}

/// Remove orphaned legacy per-window `AnyRemote.WindowsControl.<dead_pid>.*`,
/// `AnyRemote.CatalogThumbnail.<32-hex>`, and `AnyRemote.Text.Target.<32-hex>`
/// properties from live desktop windows, and reclaim orphaned Global Atom Table
/// entries left behind when earlier tracked windows were destroyed without
/// `RemovePropW`.
pub fn prune_stale_legacy_properties() -> usize {
    struct SweepContext<'a> {
        current_pid: u32,
        dead_pids: &'a mut HashMap<u32, bool>,
        stale: Vec<Vec<u16>>,
    }

    unsafe extern "system" fn collect_stale(
        _hwnd: HWND,
        name: PCWSTR,
        _value: HANDLE,
        context: usize,
    ) -> BOOL {
        if name.0 as usize <= u16::MAX as usize {
            return BOOL(1);
        }
        // SAFETY: `EnumPropsExW` supplies a valid NUL-terminated UTF-16 string
        // and synchronously borrows `SweepContext`.
        unsafe {
            let Ok(text) = name.to_string() else {
                return BOOL(1);
            };
            let ctx = &mut *(context as *mut SweepContext<'_>);
            if is_stale_legacy_marker(&text, ctx.current_pid, ctx.dead_pids) {
                ctx.stale.push(text.encode_utf16().chain(Some(0)).collect());
            }
        }
        BOOL(1)
    }

    let current_pid = std::process::id();
    let mut dead_pids = HashMap::new();
    let mut removed = 0usize;

    if let Ok(handles) = enumerate_all_bands() {
        for hwnd in handles {
            let mut ctx = SweepContext {
                current_pid,
                dead_pids: &mut dead_pids,
                stale: Vec::new(),
            };
            // SAFETY: Read-only enumeration of window properties; ctx lives through the call.
            unsafe {
                EnumPropsExW(
                    hwnd,
                    Some(collect_stale),
                    LPARAM((&mut ctx as *mut SweepContext<'_>) as isize),
                );
            }
            for prop in ctx.stale {
                // SAFETY: Removes only confirmed orphaned legacy AnyRemote properties.
                if unsafe { RemovePropW(hwnd, PCWSTR(prop.as_ptr())) }.is_ok() {
                    removed += 1;
                }
            }
        }
    }

    // Reclaim orphaned Global Atom Table entries whose windows were already
    // destroyed before RemovePropW ran. Windows does not decrement the Global
    // Atom Table refcount automatically when a window is destroyed with
    // unremoved string properties, so legacy runs can permanently fill the
    // WinSta0 table until reboot unless reclaimed explicitly.
    let mut name_buf = [0u16; 256];
    for atom in 0xC000u16..=0xFFFFu16 {
        // SAFETY: GlobalGetAtomNameW writes at most `name_buf.len()` UTF-16 code units.
        let len = unsafe { GlobalGetAtomNameW(atom, &mut name_buf) } as usize;
        if len == 0 || len >= name_buf.len() {
            continue;
        }
        let text = String::from_utf16_lossy(&name_buf[..len]);
        if is_stale_legacy_marker(&text, current_pid, &mut dead_pids) {
            // SAFETY: Deletes only confirmed orphaned legacy AnyRemote markers
            // after live top-level windows were already swept above.
            if unsafe { GlobalDeleteAtom(atom) } == 0 {
                removed += 1;
            }
        }
    }

    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_marker_classification_protects_v2_and_detects_recycled_pids() {
        let mut cache = HashMap::new();
        let current = std::process::id();

        assert!(!is_stale_legacy_marker(
            "AnyRemote.WindowsControl.v2.0",
            current,
            &mut cache
        ));
        assert!(!is_stale_legacy_marker(
            "AnyRemote.CatalogThumbnail.v2",
            current,
            &mut cache
        ));
        assert!(!is_stale_legacy_marker(
            "AnyRemote.Text.Target.v1",
            current,
            &mut cache
        ));
        assert!(is_stale_legacy_marker(
            "AnyRemote.CatalogThumbnail.6b69cccd1813589170a0dd56732291c4",
            current,
            &mut cache
        ));
        assert!(is_stale_legacy_marker(
            "AnyRemote.Text.Target.e9a307f6905e4772b0144f3e0b9a8b01",
            current,
            &mut cache
        ));
        assert!(!is_stale_legacy_marker(
            &format!("AnyRemote.WindowsControl.{current}.1798002777700280700.1.99"),
            current,
            &mut cache
        ));
        assert!(!is_stale_legacy_marker(
            &format!("Local\\AnyRemote.Text.{current}.s0"),
            current,
            &mut cache
        ));
        assert_eq!(
            legacy_text_request_pid("Local\\AnyRemote.Text.125176.s0"),
            Some(125_176)
        );
        assert_eq!(
            legacy_text_request_pid("Local\\AnyRemote.Text.Target.v1"),
            None
        );
        assert!(is_anyremote_image_path(
            r"C:\ProgramData\AnyRemote\Server\protected\bin\anyremote-windows-host.exe"
        ));
        assert!(!is_anyremote_image_path(
            r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\msedgewebview2.exe"
        ));
    }

    #[test]
    fn observed_z_order_is_bounded_and_never_silently_partial() {
        let members = HashSet::from([1, 2, 3]);
        assert_eq!(
            order_chain(3, &members, |h| match h {
                3 => Some(1),
                1 => Some(2),
                _ => None,
            })
            .unwrap(),
            [3, 1, 2]
        );
        assert!(matches!(
            order_chain(1, &members, |_| Some(1)),
            Err(Error::StateChanged)
        ));
        assert!(matches!(
            order_chain(1, &members, |_| None),
            Err(Error::StateChanged)
        ));
        assert!(matches!(
            order_chain(1, &members, |_| Some(4)),
            Err(Error::StateChanged)
        ));
    }

    #[test]
    fn mid_scan_anchor_destruction_or_reparenting_maps_to_state_changed() {
        let h1 = HWND(std::ptr::dangling_mut::<u8>().cast());
        let h2 = HWND(std::ptr::dangling_mut::<u16>().cast());

        // FindWindowExW returning ERROR_INVALID_WINDOW_HANDLE (0x80070578) when `previous` dies mid-call.
        let invalid_hwnd_err =
            windows::core::Error::from_hresult(HRESULT::from_win32(ERROR_INVALID_WINDOW_HANDLE.0));
        let res = enumerate_band_chain(
            |prev| match prev {
                None => Ok(h1),
                Some(_) => Err(invalid_hwnd_err.clone()),
            },
            |_| true,
            |_| false,
        );
        assert!(matches!(res, Err(Error::StateChanged)));

        // Reparented anchor causing FindWindowExW to return end-of-list (HRESULT 0) early.
        let res = enumerate_band_chain(
            |prev| match prev {
                None => Ok(h1),
                Some(_) => Err(windows::core::Error::empty()),
            },
            |_| true,
            |_| false,
        );
        assert!(matches!(res, Err(Error::StateChanged)));

        // Clean complete scan succeeds.
        let res = enumerate_band_chain(
            |prev| match prev {
                None => Ok(h1),
                Some(p) if p == h1 => Ok(h2),
                _ => Err(windows::core::Error::empty()),
            },
            |_| true,
            |_| true,
        )
        .unwrap();
        assert_eq!(res, vec![h1, h2]);
    }

    #[test]
    fn band_completeness_and_retained_guards_reject_mid_walk_z_order_truncation() {
        let h1 = HWND(std::ptr::dangling_mut::<u8>().cast());
        let h2 = HWND(std::ptr::dangling_mut::<u16>().cast());
        let h3 = HWND(std::ptr::dangling_mut::<u32>().cast());

        // Mid-walk Z-order reorder truncates h2/h3 while they remain live desktop children.
        assert!(matches!(
            verify_band_completeness(&[h1], &[h1, h2, h3], |_| true),
            Err(Error::StateChanged)
        ));

        // Window skipped mid-walk while still live on the desktop.
        assert!(matches!(
            verify_band_completeness(&[h1, h3], &[h1, h2, h3], |h| h == h2),
            Err(Error::StateChanged)
        ));

        // Window genuinely destroyed or reparented away from desktop root is allowed.
        assert!(verify_band_completeness(&[h1, h3], &[h1, h2, h3], |h| h != h2).is_ok());

        // Retained guard rejects dropping a live window (e.g. immersive/topmost band)
        // missing from `present`, while permitting genuinely closed ones to drop.
        let retained = HashMap::from([
            (h1.0 as usize, true),
            (h2.0 as usize, true),
            (h3.0 as usize, false),
        ]);
        let present = HashSet::from([h1.0 as usize]);
        assert!(has_missing_live_retained(&retained, &present, |&live| live));

        let present_with_live = HashSet::from([h1.0 as usize, h2.0 as usize]);
        assert!(!has_missing_live_retained(
            &retained,
            &present_with_live,
            |&live| live
        ));
    }

    #[test]
    fn repeated_live_discover_stays_fast_with_negative_uipi_cache() {
        let tracker = WindowTracker::new().expect("create live WindowTracker");
        // Warmup sweep populates retained leases + UIPI negative cache.
        let first = tracker.discover().expect("initial discover");
        let start = std::time::Instant::now();
        let mut worst = std::time::Duration::ZERO;
        let mut last_windows = first.windows.len();
        let mut last_unavail = first.unavailable.len();
        for _ in 0..5 {
            let t0 = std::time::Instant::now();
            if let Ok(snap) = tracker.discover() {
                last_windows = snap.windows.len();
                last_unavail = snap.unavailable.len();
            }
            worst = worst.max(t0.elapsed());
        }
        let avg = start.elapsed() / 5;
        eprintln!(
            "live discover: total_5={:?} avg={:?} worst={:?} windows={last_windows} unavailable={last_unavail}",
            start.elapsed(),
            avg,
            worst
        );
        assert!(
            avg < std::time::Duration::from_millis(80)
                && worst < std::time::Duration::from_millis(250),
            "warm discover() regressed to avg={:?} worst={:?} (windows={last_windows}, unavailable={last_unavail})",
            avg,
            worst
        );
    }

    #[test]
    fn discover_visible_skips_untracked_hidden_windows_while_keeping_visible_ones() {
        let tracker = WindowTracker::new().expect("create live WindowTracker");
        let full = tracker.discover().expect("full discover");
        let visible = tracker.discover_visible().expect("visible discover");
        let full_visible_count = full.windows.iter().filter(|w| w.snapshot.visible).count();
        assert!(
            visible.windows.len() <= full.windows.len(),
            "discover_visible ({}) must not exceed full discover ({})",
            visible.windows.len(),
            full.windows.len()
        );
        // Every visible window from full discover must remain reachable unless
        // it disappeared concurrently.
        assert!(
            visible
                .windows
                .iter()
                .filter(|w| w.snapshot.visible)
                .count()
                >= full_visible_count.saturating_sub(2)
        );
    }
}
