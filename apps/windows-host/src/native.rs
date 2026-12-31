use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{TrackedWindow, WindowSnapshot};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::{
    Foundation::{LPARAM, RECT, WPARAM},
    Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    System::{
        Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
            CoUninitialize,
        },
        Threading::GetCurrentThreadId,
    },
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

pub(crate) mod desktop_windows;
mod placement;
pub(crate) mod stage_shield;
pub(crate) use placement::{
    ResizeNotApplied, ResizePlan, WorkArea, apply_resize_plan, fit_for_invisible_frame,
    fit_outer_rect,
};
pub(crate) use stage_shield::StageShield;

pub(crate) struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

pub(crate) struct Apartment;

pub(crate) struct SingleThreadedApartment;

/// Retains the selected process lifetime so a reused PID cannot inherit a grant.
pub(crate) struct ProcessLease {
    handle: windows::Win32::Foundation::HANDLE,
    pid: u32,
}
impl ProcessLease {
    pub fn open(pid: u32) -> Result<Self> {
        use windows::Win32::System::Threading::*;
        // SAFETY: read/wait only; the handle is owned and closed exactly once.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }?;
        Ok(Self { handle, pid })
    }
    /// Adopt an owned process handle (such as `SHELLEXECUTEINFOW::hProcess`
    /// created with `SEE_MASK_NOCLOSEPROCESS`). Always takes ownership of `handle`.
    ///
    /// # Safety
    /// `handle` must be a valid owned process handle granting query and synchronize rights.
    pub unsafe fn from_owned_raw(handle: windows::Win32::Foundation::HANDLE) -> Result<Self> {
        // SAFETY: caller transferred ownership of `handle`; wrap immediately so error paths close it.
        let pid = unsafe { windows::Win32::System::Threading::GetProcessId(handle) };
        let lease = Self { handle, pid };
        ensure!(pid != 0, "cannot query PID of adopted process handle");
        Ok(lease)
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.handle
    }
    pub fn into_raw_handle(self) -> windows::Win32::Foundation::HANDLE {
        let raw = self.handle;
        std::mem::forget(self);
        raw
    }
    pub fn duplicate(&self) -> Result<Self> {
        use windows::Win32::{
            Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE},
            System::Threading::GetCurrentProcess,
        };
        let mut handle = HANDLE::default();
        // SAFETY: duplicate a retained process object, never reopen a numeric PID.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.handle,
                GetCurrentProcess(),
                &mut handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )?;
        }
        Ok(Self {
            handle,
            pid: self.pid,
        })
    }
    pub fn alive(&self) -> bool {
        // SAFETY: querying the retained process lifetime never blocks.
        unsafe {
            windows::Win32::System::Threading::WaitForSingleObject(self.handle, 0)
                == windows::Win32::Foundation::WAIT_TIMEOUT
        }
    }
}
impl Drop for ProcessLease {
    fn drop(&mut self) {
        // SAFETY: this owns the process handle.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

// SAFETY: ProcessLease owns an independent kernel process handle with no thread affinity.
unsafe impl Send for ProcessLease {}
pub(crate) fn trace(stage: &str, attachment: Option<u64>) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_micros())
        .unwrap_or(0);
    // SAFETY: queries the calling thread without changing its state.
    let thread = unsafe { GetCurrentThreadId() };
    crate::diagnostic!(
        "{}",
        serde_json::json!({"event":"lifecycle","stage":stage,"attachment":attachment,"at_unix_us":at,"pid":std::process::id(),"tid":thread})
    );
}
impl Apartment {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: one explicit MTA reference is owned by this runtime thread until all native resources drop.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful initialization on this same runtime thread.
        unsafe { CoUninitialize() };
    }
}

impl SingleThreadedApartment {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: initializes a private STA on a dedicated worker thread for Shell icon handlers.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok() }?;
        Ok(Self)
    }
}

impl Drop for SingleThreadedApartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful STA initialization on this worker thread.
        unsafe { CoUninitialize() };
    }
}

impl PhysicalPixels {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: this changes only the host's runtime thread before native resources are created.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(!previous.0.is_null(), "enable physical-pixel host geometry");
        Ok(Self(previous))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: restores this thread's saved context after its owned resources are dropped.
        let _ = unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

pub(crate) fn title(target: &TrackedWindow) -> Result<String> {
    target.validate()?;
    let mut text = [0_u16; 512];
    // SAFETY: bounded writable UTF-16 storage; GetWindowText does not send to another process's proc.
    let count = unsafe { GetWindowTextW(target.hwnd(), &mut text) };
    target.validate()?;
    Ok(String::from_utf16_lossy(&text[..count.max(0) as usize]))
}

pub(crate) fn monitor_dpi(target: &TrackedWindow) -> Result<u32> {
    target.validate()?;
    let dpi = monitor_dpi_for_hwnd(target.hwnd())?;
    target.validate()?;
    Ok(dpi)
}

pub(crate) fn monitor_dpi_for_hwnd(hwnd: windows::Win32::Foundation::HWND) -> Result<u32> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    // This code runs on the host's per-monitor-aware physical geometry thread,
    // using the same effective-DPI query as the display catalog. A minimized
    // window is assigned to the monitor of its restored position by User32.
    // SAFETY: read-only validity and monitor DPI queries on local storage.
    let (valid, x, y) = unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err(anyremote_windows_control::Error::StaleTarget.into());
        }
        let (mut x, mut y) = (0, 0);
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y)?;
        (true, x, y)
    };
    ensure!(valid && x != 0 && x == y, "invalid effective monitor DPI");
    Ok(x)
}

/// Read the current nominal refresh rate in Hz of a Win32 `HMONITOR` via
/// `GetMonitorInfoW` + `EnumDisplaySettingsW`. Returns `None` if unavailable
/// or reported as the Win32 "default" sentinel (`<= 1`).
pub(crate) fn monitor_refresh_hz(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<u32> {
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITORINFOEXW,
    };
    use windows::core::PCWSTR;

    if monitor.is_invalid() {
        return None;
    }

    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: read-only monitor info query with initialized cbSize.
    if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
        return None;
    }

    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `info.szDevice` is NUL-terminated by `GetMonitorInfoW` and `mode.dmSize` is initialized.
    if !unsafe {
        EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    }
    .as_bool()
    {
        return None;
    }

    (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
}

/// Read the current nominal refresh rate in Hz of the monitor hosting `hwnd`.
pub(crate) fn window_refresh_hz(hwnd: windows::Win32::Foundation::HWND) -> Option<u32> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};

    // SAFETY: read-only monitor lookup for a window handle.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_refresh_hz(monitor)
}

/// Physical screen rectangle `[left, top, right, bottom]` of the monitor
/// nearest to the given physical screen rectangle.
pub(crate) fn rect_monitor_rect(rect: [i32; 4]) -> Option<[i32; 4]> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };

    let query = RECT {
        left: rect[0],
        top: rect[1],
        right: rect[2],
        bottom: rect[3],
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only monitor geometry lookup with initialized cbSize.
    let ok = unsafe {
        let monitor = MonitorFromRect(&query, MONITOR_DEFAULTTONEAREST);
        !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info).as_bool()
    };
    let r = info.rcMonitor;
    (ok && r.right > r.left && r.bottom > r.top).then_some([r.left, r.top, r.right, r.bottom])
}

pub(crate) fn classify_monitor_fullscreen(
    window: anyremote_windows_control::Rect,
    client: anyremote_windows_control::Rect,
    maximized: bool,
    style: u32,
    monitor: RECT,
    work: RECT,
) -> bool {
    // Allow up to 2px client inset when the outer window already spans the full
    // monitor `rcMonitor` (some custom-chrome frameworks leave a 1px bottom
    // client inset even in true monitor fullscreen while retaining WS_CAPTION).
    const FULLSCREEN_CLIENT_TOLERANCE: i32 = 2;

    if monitor.right <= monitor.left || monitor.bottom <= monitor.top {
        return false;
    }
    let covers_monitor = window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom;
    if !covers_monitor {
        return false;
    }
    let client_covers_monitor = client.left <= monitor.left + FULLSCREEN_CLIENT_TOLERANCE
        && client.top <= monitor.top + FULLSCREEN_CLIENT_TOLERANCE
        && client.right >= monitor.right - FULLSCREEN_CLIENT_TOLERANCE
        && client.bottom >= monitor.bottom - FULLSCREEN_CLIENT_TOLERANCE;
    let borderless = (style & WS_CAPTION.0) != WS_CAPTION.0;
    let monitor_has_taskbar = monitor != work;
    (monitor_has_taskbar && client_covers_monitor)
        || (!maximized && (client_covers_monitor || borderless))
}

/// True when `target` is visible, unminimized, and spans the full physical
/// monitor (`rcMonitor`) in borderless/fullscreen mode rather than an ordinary
/// maximized work-area placement.
pub(crate) fn is_monitor_fullscreen(target: &TrackedWindow, snapshot: &WindowSnapshot) -> bool {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    if !snapshot.visible || snapshot.minimized || target.validate().is_err() {
        return false;
    }
    let Ok(_pixels) = PhysicalPixels::new() else {
        return false;
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: read-only monitor and style queries on a validated HWND.
    let (ok, style) = unsafe {
        let monitor = MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST);
        let ok = GetMonitorInfoW(monitor, &mut info).as_bool();
        let style = GetWindowLongPtrW(target.hwnd(), GWL_STYLE) as u32;
        (ok, style)
    };
    if !ok || target.validate().is_err() {
        return false;
    }
    classify_monitor_fullscreen(
        snapshot.window,
        snapshot.client,
        snapshot.maximized,
        style,
        info.rcMonitor,
        info.rcWork,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationAttempt {
    Foreground,
    Pending,
    NotForeground,
}

pub(crate) fn activate(
    target: &TrackedWindow,
    connection: u64,
    request_id: u64,
) -> Result<ActivationAttempt> {
    target.validate()?;
    let started = Instant::now();
    let requested_at_unix_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_micros());
    // SAFETY: the strong window lease is checked before operating on this explicit target.
    let (calling_tid, target_tid, target_pid, before, after, minimized, returned) = unsafe {
        let calling_tid = GetCurrentThreadId();
        let mut target_pid = 0;
        let target_tid = GetWindowThreadProcessId(target.hwnd(), Some(&mut target_pid));
        let before = GetForegroundWindow();
        let minimized = IsIconic(target.hwnd()).as_bool();
        if minimized {
            let _ = ShowWindowAsync(target.hwnd(), SW_RESTORE);
        }
        let returned = SetForegroundWindow(target.hwnd()).as_bool();
        let after = GetForegroundWindow();
        (
            calling_tid,
            target_tid,
            target_pid,
            before,
            after,
            minimized,
            returned,
        )
    };
    let validation = target.validate();
    // Preserve the native return and both observations: a delayed transition must
    // not be diagnosed as a policy denial solely from the immediate HWND sample.
    crate::diagnostic!(
        "{}",
        serde_json::json!({
            "event":"activation_attempt",
            "connection_id":connection,
            "request_id":request_id,
            "requested_at_unix_us":requested_at_unix_us,
            "elapsed_us":started.elapsed().as_micros(),
            "calling_pid":std::process::id(),
            "calling_tid":calling_tid,
            "target_pid":target_pid,
            "target_tid":target_tid,
            "target_hwnd":target.hwnd().0 as usize,
            "window_id":target.id().value(),
            "foreground_before":before.0 as usize,
            "foreground_after":after.0 as usize,
            "minimized_before":minimized,
            "set_foreground_returned":returned,
            "identity_valid_after":validation.is_ok(),
        })
    );
    validation?;
    if after == target.hwnd() {
        Ok(ActivationAttempt::Foreground)
    } else if returned {
        Ok(ActivationAttempt::Pending)
    } else {
        Ok(ActivationAttempt::NotForeground)
    }
}

pub(crate) fn resize(target: &TrackedWindow, size: [u32; 2]) -> Result<[u32; 2]> {
    set_client_extent(target, size)?;
    // Our SetWindowPos can deliver its own WinEvent in the middle of the
    // immediate readback. Reobserve once without issuing a second resize.
    let actual = match target.snapshot() {
        Err(anyremote_windows_control::Error::StateChanged) => target.snapshot(),
        snapshot => snapshot,
    }?;
    let content = crate::window_frame::root_content_rect(&actual);
    Ok([content.width(), content.height()])
}

pub(crate) fn set_client_extent(target: &TrackedWindow, size: [u32; 2]) -> Result<()> {
    ensure!(
        size.iter().all(|n| (64..=8192).contains(n)),
        "client size must be 64..=8192 physical pixels"
    );
    let snapshot = target.snapshot()?;
    set_outer_extent(target, client_outer_extent(&snapshot, size)?)
}

pub(crate) fn client_outer_extent(snapshot: &WindowSnapshot, size: [u32; 2]) -> Result<[i32; 2]> {
    let content = crate::window_frame::root_content_rect(snapshot);
    let extent = |requested: u32, outer: u32, inner: u32| {
        i32::try_from(i64::from(requested) + i64::from(outer) - i64::from(inner))
            .ok()
            .filter(|n| *n > 0)
            .context("invalid observed window frame extent")
    };
    // Custom WM_NCCALCSIZE chrome can have the same style as a standard
    // caption. Measure the active HWND's presented content rect at its current DPI.
    let width = extent(size[0], snapshot.window.width(), content.width())?;
    let height = extent(size[1], snapshot.window.height(), content.height())?;
    Ok([width, height])
}

pub(crate) fn set_outer_extent(target: &TrackedWindow, [width, height]: [i32; 2]) -> Result<()> {
    ensure!(width > 0 && height > 0, "invalid outer window extent");
    target.validate()?;
    // SAFETY: only the explicitly attached target is resized; source position and z-order are preserved.
    unsafe {
        SetWindowPos(
            target.hwnd(),
            None,
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
    .context("resize attached window")
}

pub(crate) fn capture_origin(snapshot: &WindowSnapshot, frame_size: [u32; 2]) -> Result<[i32; 2]> {
    let mut bounds = RECT::default();
    // SAFETY: bounds is correctly sized output for the DWM extended-frame attribute.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            snapshot.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok()
        && [bounds.right - bounds.left, bounds.bottom - bounds.top] == frame_size.map(|n| n as i32)
    {
        return Ok([bounds.left, bounds.top]);
    }
    if [snapshot.window.width(), snapshot.window.height()] == frame_size {
        return Ok([snapshot.window.left, snapshot.window.top]);
    }
    anyhow::bail!("captured extent does not match current DWM/window geometry")
}

/// Best-effort capture origin for a continuously animating owned popup (such as
/// a browser tab hover card) whose live DWM bounds may be one VBlank ahead of
/// the freshly delivered WGC texture extent. Never used for the authoritative
/// root window.
pub(crate) fn capture_origin_relaxed(snapshot: &WindowSnapshot) -> [i32; 2] {
    let mut bounds = RECT::default();
    // SAFETY: bounds is correctly sized output for the DWM extended-frame attribute.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            snapshot.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut bounds as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok() {
        [bounds.left, bounds.top]
    } else {
        [snapshot.window.left, snapshot.window.top]
    }
}

pub(crate) fn wake_thread(thread_id: u32, message: u32) {
    // SAFETY: a pointer-free wake message is posted only after the runtime creates its queue.
    unsafe {
        let _ = PostThreadMessageW(thread_id, message, WPARAM(0), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::native_test_desktop;
    use anyremote_windows_control::WindowTracker;
    use std::cell::Cell;
    use windows::{
        Win32::Foundation::{HWND, LRESULT},
        core::w,
    };

    thread_local! {
        static CUSTOM_RESIZE_WRITES: Cell<usize> = const { Cell::new(0) };
    }

    /// Simulates an app that paints its entire caption and caps its client width.
    unsafe extern "system" fn custom_frame(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCCALCSIZE => LRESULT(0),
            WM_WINDOWPOSCHANGING => {
                // SAFETY: User32 supplies a mutable WINDOWPOS for this message.
                let position = unsafe { &mut *(lp.0 as *mut WINDOWPOS) };
                if !position.flags.contains(SWP_NOSIZE) {
                    CUSTOM_RESIZE_WRITES.with(|writes| writes.set(writes.get() + 1));
                }
                position.cx = position.cx.min(420);
                LRESULT(0)
            }
            // SAFETY: forward the unchanged native message for this test HWND.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    #[test]
    fn unaware_source_reports_its_display_scale_independently() {
        let _dpi = PhysicalPixels::new().unwrap();
        let hidden = || {
            // SAFETY: create an invisible top-level HWND on this thread at the
            // primary monitor's origin. The system owns the STATIC class.
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    None,
                    WS_POPUP,
                    0,
                    0,
                    30,
                    30,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            }
        };
        let aware = hidden();
        // SAFETY: scope the awareness change to creating the legacy test HWND.
        let context = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) };
        assert!(!context.0.is_null());
        let legacy = hidden();
        // SAFETY: restore the host's measurement context before any reads.
        unsafe { SetThreadDpiAwarenessContext(context) };
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(legacy).unwrap();
        let window_dpi = target.snapshot().unwrap().dpi;
        let display_dpi = monitor_dpi(&target).unwrap();
        // SAFETY: the per-monitor-aware reference HWND is on the same monitor.
        let reference_dpi = unsafe { GetDpiForWindow(aware) };
        assert_eq!(window_dpi, 96);
        assert_eq!(display_dpi, reference_dpi);
        eprintln!("legacy HWND DPI {window_dpi}, display DPI {display_dpi}");
        // Use whole DIPs at both scales so the OS has no fractional legacy
        // pixels to round during cross-awareness SetWindowPos.
        let requested = [display_dpi * 2, display_dpi * 3];
        assert_eq!(resize(&target, requested).unwrap(), requested);
        drop(target);
        drop(tracker);
        // SAFETY: both hidden HWNDs are owned by this test thread.
        unsafe {
            DestroyWindow(legacy).unwrap();
            DestroyWindow(aware).unwrap();
        }
    }

    #[test]
    fn custom_frame_resize_measures_real_client_and_reports_application_constraints() {
        if native_test_desktop::isolated(concat!(
            module_path!(),
            "::custom_frame_resize_measures_real_client_and_reports_application_constraints"
        )) {
            return;
        }
        native_test_desktop::run(custom_frame_resize);
    }

    fn custom_frame_resize() {
        let _dpi = PhysicalPixels::new().unwrap();
        let class = w!("AnyRemoteHostCustomFrameResizeTest");
        let window_class = WNDCLASSW {
            lpszClassName: class,
            lpfnWndProc: Some(custom_frame),
            ..Default::default()
        };
        // SAFETY: the static class and procedure remain live until destruction.
        // No visible style or activation is requested on the test desktop.
        let hwnd = unsafe {
            assert_ne!(RegisterClassW(&window_class), 0);
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                None,
                WS_OVERLAPPEDWINDOW,
                40,
                40,
                300,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        // SAFETY: an independent hidden own HWND is only a location-event
        // marker; no visibility, activation, or mutation of another app occurs.
        let marker = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                None,
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let tracker = WindowTracker::new().unwrap();
        let target = tracker.track(hwnd).unwrap();
        let marker_target = tracker.track(marker).unwrap();
        native_test_desktop::location_marker(&tracker, &marker_target);
        CUSTOM_RESIZE_WRITES.with(|writes| writes.set(0));
        assert_eq!(resize(&target, [360, 230]).unwrap(), [360, 230]);
        assert_eq!(CUSTOM_RESIZE_WRITES.with(Cell::get), 1);
        // The first resize's asynchronous WinEvent must be observed before the
        // next operation's pre-write snapshot. Never repeat either native write.
        native_test_desktop::location_marker(&tracker, &marker_target);
        assert_eq!(resize(&target, [560, 280]).unwrap(), [420, 280]);
        assert_eq!(CUSTOM_RESIZE_WRITES.with(Cell::get), 2);
        native_test_desktop::location_marker(&tracker, &marker_target);
        let actual = target.snapshot().unwrap();
        assert_eq!([actual.client.width(), actual.client.height()], [420, 280]);
        assert_eq!([actual.window.left, actual.window.top], [40, 40]);
        assert!(!actual.visible && !actual.foreground);
        drop(target);
        drop(marker_target);
        drop(tracker);
        // SAFETY: the test owns this hidden HWND and its class on this thread.
        unsafe {
            DestroyWindow(hwnd).unwrap();
            DestroyWindow(marker).unwrap();
            UnregisterClassW(class, None).unwrap();
        }
    }

    #[test]
    fn monitor_fullscreen_distinguishes_borderless_fullscreen_from_maximized_windows() {
        use anyremote_windows_control::Rect;
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work_with_taskbar = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let full = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        // Maximized browser on a monitor with a taskbar: window overhangs 8px on
        // sides/top, client stops above taskbar -> NOT fullscreen.
        assert!(!classify_monitor_fullscreen(
            Rect {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1040,
            },
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1032,
            },
            true,
            WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0,
            mon,
            work_with_taskbar,
        ));
        // Maximized browser on a monitor with auto-hidden taskbar (rcWork == rcMonitor)
        // stays maximized -> NOT fullscreen.
        assert!(!classify_monitor_fullscreen(
            Rect {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1088,
            },
            full,
            true,
            WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0,
            mon,
            mon,
        ));
        // Normal Chrome window manually stretched on taskbar-less monitor still has
        // WS_CAPTION and 8px resize insets -> NOT fullscreen.
        assert!(!classify_monitor_fullscreen(
            full,
            Rect {
                left: 8,
                top: 0,
                right: 1912,
                bottom: 1072,
            },
            false,
            WS_OVERLAPPEDWINDOW.0,
            mon,
            mon,
        ));
        // Chrome/Edge HTML5 <video> or F11 fullscreen on a monitor with taskbar -> fullscreen.
        assert!(classify_monitor_fullscreen(
            full,
            full,
            false,
            WS_POPUP.0 | WS_CLIPCHILDREN.0,
            mon,
            work_with_taskbar,
        ));
        // Borderless fullscreen on an auto-hide / secondary monitor (rcWork == rcMonitor) -> fullscreen.
        assert!(classify_monitor_fullscreen(
            full,
            full,
            false,
            WS_CLIPCHILDREN.0 | WS_CLIPSIBLINGS.0,
            mon,
            mon,
        ));
        // Custom-caption app (retains WS_CAPTION bit, strips borders via WM_NCCALCSIZE)
        // in unmaximized fullscreen covering rcMonitor -> fullscreen.
        assert!(classify_monitor_fullscreen(
            full,
            full,
            false,
            WS_OVERLAPPEDWINDOW.0,
            mon,
            work_with_taskbar,
        ));
        // Custom-chrome app in true monitor fullscreen whose WM_NCCALCSIZE
        // leaves a 1px bottom client inset while retaining WS_CAPTION (even if
        // WS_MAXIMIZE remains set) -> fullscreen.
        assert!(classify_monitor_fullscreen(
            full,
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1079,
            },
            true,
            WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0,
            mon,
            work_with_taskbar,
        ));
        // Maximized custom-chrome app overhanging rcWork without covering rcMonitor
        // (e.g. 26px border overhang into taskbar band) -> NOT fullscreen.
        assert!(!classify_monitor_fullscreen(
            Rect {
                left: 0,
                top: 0,
                right: 1946,
                bottom: 1058,
            },
            Rect {
                left: 0,
                top: 0,
                right: 1946,
                bottom: 1057,
            },
            true,
            WS_OVERLAPPEDWINDOW.0 | WS_MAXIMIZE.0,
            mon,
            work_with_taskbar,
        ));
    }
}
