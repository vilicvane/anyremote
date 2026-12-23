//! Coexisting virtual twin displays for the interactive Console session via
//! `AnyRemote Console Display` (UMDF 2.25 / IddCx 1.4, `IDDCX_ADAPTER_FLAGS_NONE`).
//!
//! Unlike the exclusive RDS remote display driver, these twin outputs coexist
//! alongside the workstation's physical monitors:
//! - At boot / idle (and whenever zero windows are mapped), `Count = 0` so no
//!   ghost monitor exists on the workstation.
//! - While a remote client maps windows, `1..=8` twin virtual monitors arrive
//!   at the exact client resolutions/refresh rates, positioned flush outside all
//!   physical monitors (preserving exact relative client coordinates), with
//!   per-monitor DPI (`DisplayConfigSetDeviceInfo`) and work areas (`SPI_SETWORKAREA`).
//! - An overlapped cancelable `HoldSession` IOCTL guarantees immediate automatic
//!   monitor departure if the Host process ever terminates abruptly.
//! - Before departing virtual monitors, any remaining mapped or newly created
//!   windows on twin monitors are returned cleanly onto the physical desktop.

use super::{
    Device, MAX_PATHS, STANDARD_PERCENT, twin::twin_scale_percent, twin_effective_dpi, wide,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::WorkspaceMonitor;
use anyremote_windows_control::{DisplayTracker, Rect};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::*,
            Display::{
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
                DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_0,
                DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
                DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
                DISPLAYCONFIG_SOURCE_MODE, DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo,
                GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
                QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
                SetDisplayConfig,
            },
        },
        Foundation::{
            CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, HWND, LPARAM, LUID,
            POINTL, RECT, WIN32_ERROR,
        },
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromWindow},
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            IO::{CancelIoEx, DeviceIoControl, OVERLAPPED},
            RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
            Threading::{CreateEventW, GetCurrentProcessId, WaitForSingleObject},
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowRect,
                IsIconic, IsWindowVisible, IsZoomed, SPI_SETWORKAREA, SW_SHOWMAXIMIZED,
                SW_SHOWNORMAL, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
                SetWindowPos, ShowWindowAsync, SystemParametersInfoW, WS_EX_TOOLWINDOW,
            },
        },
    },
    core::{BOOL, GUID, PCWSTR},
};

const CONSOLE_INTERFACE: GUID = GUID::from_u128(0x7b4a2e91_3c8f_4d1a_926e_541b8ac30f47);
const GET_MONITORS: u32 = (0x22 << 16) | (1 << 14) | (0x820 << 2);
const SET_MONITORS: u32 = (0x22 << 16) | (2 << 14) | (0x821 << 2);
const HOLD_SESSION: u32 = (0x22 << 16) | (2 << 14) | (0x822 << 2);
const DEFAULT_REFRESH_HZ: u32 = 120;
const PNP_AUTO_EXTEND_WAIT: Duration = Duration::from_millis(1200);
const SDC_SETTLE_COOLDOWN: Duration = Duration::from_secs(2);

const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;
const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = 0xffff_ffff;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConsoleMonitorSpec {
    width: u32,
    height: u32,
    refresh_rate: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConsoleMonitors {
    version: u32,
    count: u32,
    monitors: [ConsoleMonitorSpec; MAX_PATHS],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConsoleMonitorRuntime {
    spec: ConsoleMonitorSpec,
    adapter_luid_low: u32,
    adapter_luid_high: i32,
    target_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConsoleMonitorsState {
    version: u32,
    count: u32,
    monitors: [ConsoleMonitorRuntime; MAX_PATHS],
}

#[repr(C)]
struct DisplayConfigGetDpiScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSetDpiScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

/// Holds one pending cancelable `HoldSession` overlapped IOCTL on a dedicated
/// device handle. Closing or crashing the process cancels the IRP immediately
/// in kernel mode, prompting the driver's `EvtIoCanceledOnQueue` to depart all
/// virtual monitors automatically.
struct ConsoleLease {
    device: Device,
    overlapped: Box<OVERLAPPED>,
    event: HANDLE,
}

impl ConsoleLease {
    fn open(interface: &str) -> Result<Self> {
        let path = wide(interface);
        // SAFETY: opens the verified Console Display control interface for an
        // overlapped lease request; no handle inheritance.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_OVERLAPPED
                    | SECURITY_SQOS_PRESENT
                    | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .context("open console twin display lease handle")?;
        let device = Device(handle);

        // SAFETY: anonymous manual-reset event owned by ConsoleLease.
        let event = unsafe { CreateEventW(None, true, false, None) }
            .context("create console display lease event")?;
        let mut overlapped = Box::new(OVERLAPPED {
            hEvent: event,
            ..Default::default()
        });

        let mut returned = 0u32;
        // SAFETY: `overlapped` is heap-boxed and pinned for the lifetime of
        // `ConsoleLease` (Drop cancels and waits on `event` before freeing).
        let res = unsafe {
            DeviceIoControl(
                device.0,
                HOLD_SESSION,
                None,
                0,
                None,
                0,
                Some(&mut returned),
                Some(&mut *overlapped),
            )
        };
        match res {
            Ok(()) => {
                // Unexpected immediate completion means the lease is not held.
                // SAFETY: clean up event before returning error.
                unsafe {
                    let _ = CloseHandle(event);
                }
                bail!("console display HoldSession completed unexpectedly");
            }
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => Ok(Self {
                device,
                overlapped,
                event,
            }),
            Err(err) => {
                // SAFETY: clean up event before returning error.
                unsafe {
                    let _ = CloseHandle(event);
                }
                Err(err).context("console display HoldSession IOCTL failed")
            }
        }
    }
}

impl Drop for ConsoleLease {
    fn drop(&mut self) {
        // SAFETY: cancel the pinned overlapped IOCTL and wait for completion
        // before `self.overlapped` is freed so UMDF/kernel never touches freed memory.
        unsafe {
            let _ = CancelIoEx(self.device.0, Some(&*self.overlapped));
            let _ = WaitForSingleObject(self.event, 1_000);
            let _ = CloseHandle(self.event);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhysicalReturnPlan {
    Normal { outer: Rect },
    Maximized { normal: Rect },
}

pub(crate) struct ConsoleTwinDisplays {
    pub(crate) connection: u64,
    control: Device,
    _lease: ConsoleLease,
    tracker: DisplayTracker,
    confirmed_client: Option<Vec<WorkspaceMonitor>>,
    twin_offset: [i32; 2],
    twin_devices: Vec<[u16; 32]>,
    active_count: u32,
    return_cascade_slot: usize,
    arrived_at: Option<Instant>,
    last_sdc: Option<(ConsoleMonitors, [i32; 2], Instant)>,
}

/// Fast read-only probe for whether `AnyRemote Console Display` is installed
/// and this process is running in the active interactive Console session.
pub(crate) fn is_available() -> bool {
    in_active_console_session() && find_console_interface().is_ok()
}

fn in_active_console_session() -> bool {
    let mut session = 0u32;
    // SAFETY: read-only session ID lookup for the current process and active console.
    unsafe {
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err() || session == 0 {
            return false;
        }
        let console = WTSGetActiveConsoleSessionId();
        console != 0 && console != u32::MAX && session == console
    }
}

fn find_console_interface() -> Result<String> {
    for _ in 0..3 {
        let mut count = 0u32;
        // SAFETY: read-only PnP device interface enumeration for our private GUID.
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut count,
                &CONSOLE_INTERFACE,
                PCWSTR::null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            result == CR_SUCCESS && (2..=32768).contains(&count),
            "console twin display interface unavailable"
        );
        let mut list = vec![0u16; count as usize];
        // SAFETY: buffer size matches reported UTF-16 length.
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &CONSOLE_INTERFACE,
                PCWSTR::null(),
                &mut list,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(
            result == CR_SUCCESS,
            "console twin display discovery failed: {}",
            result.0
        );
        let end = list
            .iter()
            .position(|&c| c == 0)
            .filter(|&i| i > 0)
            .context("empty console twin display interface list")?;
        return Ok(String::from_utf16(&list[..end])?);
    }
    bail!("console twin display interface changed during discovery")
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// If Windows CCD has already auto-extended all twin monitors at exact desired
/// resolutions with zero overlap against physical monitors and preserving the
/// exact relative coordinates between all `client` monitors, adopt that offset
/// directly without invoking `SetDisplayConfig` (avoiding any extra modeset
/// flash on the workstation's physical monitors).
pub(crate) fn adopt_existing_twin_offset(
    physical: &[Rect],
    client: &[WorkspaceMonitor],
    active_twin_rects: &[Rect],
) -> Option<[i32; 2]> {
    if physical.is_empty() || client.is_empty() || active_twin_rects.len() != client.len() {
        return None;
    }
    let dx = active_twin_rects[0].left.checked_sub(client[0].bounds[0])?;
    let dy = active_twin_rects[0].top.checked_sub(client[0].bounds[1])?;
    for (want, actual) in client.iter().zip(active_twin_rects) {
        let want_w = want.bounds[2].checked_sub(want.bounds[0])?;
        let want_h = want.bounds[3].checked_sub(want.bounds[1])?;
        if actual.left != want.bounds[0].checked_add(dx)?
            || actual.top != want.bounds[1].checked_add(dy)?
            || actual.right != actual.left.checked_add(want_w)?
            || actual.bottom != actual.top.checked_add(want_h)?
        {
            return None;
        }
        if physical.iter().any(|phys| rects_overlap(*actual, *phys)) {
            return None;
        }
    }
    Some([dx, dy])
}

/// Compute a 2D translation `[dx, dy]` placing ALL `client` monitors strictly
/// to the right of ALL `physical` monitors with zero overlap and flush edge
/// contact so Windows `SetDisplayConfig` preserves every relative coordinate
/// across `1..=8` client monitors without shifting them.
pub(crate) fn compute_twin_offset(
    physical: &[Rect],
    client: &[WorkspaceMonitor],
) -> Result<[i32; 2]> {
    ensure!(!physical.is_empty(), "no active physical monitors found");
    ensure!(!client.is_empty(), "empty client monitor topology");

    let rightmost_phys = physical
        .iter()
        .copied()
        .max_by(|a, b| a.right.cmp(&b.right).then_with(|| b.top.cmp(&a.top)))
        .expect("non-empty physical monitors");

    let leftmost_client = client
        .iter()
        .copied()
        .min_by(|a, b| {
            a.bounds[0]
                .cmp(&b.bounds[0])
                .then_with(|| a.bounds[1].cmp(&b.bounds[1]))
        })
        .expect("non-empty client monitors");

    let dx = rightmost_phys
        .right
        .checked_sub(leftmost_client.bounds[0])
        .context("twin x offset overflow")?;
    let dy = rightmost_phys
        .top
        .checked_sub(leftmost_client.bounds[1])
        .context("twin y offset overflow")?;
    Ok([dx, dy])
}

/// Plan a clean, visible physical-monitor return placement for a window that
/// was newly created while mapped on a twin virtual monitor (or whose original
/// physical monitor is no longer attached).
///
/// Scales logical dimensions from `source_dpi` to `target_dpi`, clamps to fit
/// strictly inside `target_work`, and cascades across `cascade_slot` so
/// multiple returning windows never pile blindly on top of each other.
pub(crate) fn plan_physical_return(
    current_outer: Rect,
    maximized: bool,
    source_dpi: u32,
    target_work: Rect,
    target_dpi: u32,
    cascade_slot: usize,
) -> PhysicalReturnPlan {
    let src_dpi = source_dpi.max(96);
    let dst_dpi = target_dpi.max(96);
    let work_w = i64::from(target_work.width()).max(1);
    let work_h = i64::from(target_work.height()).max(1);
    let scale_px = |px: i64| -> i64 { (px * i64::from(dst_dpi) + 48) / 96 };

    if maximized {
        // Choose a clean 75% restored rectangle inside target_work so un-maximizing
        // later on the physical monitor lands comfortably onscreen.
        let min_w = work_w.min(scale_px(480));
        let min_h = work_h.min(scale_px(320));
        let norm_w = ((work_w * 3) / 4).clamp(min_w, work_w);
        let norm_h = ((work_h * 3) / 4).clamp(min_h, work_h);
        let left = i64::from(target_work.left) + (work_w - norm_w) / 2;
        let top = i64::from(target_work.top) + (work_h - norm_h) / 2;
        return PhysicalReturnPlan::Maximized {
            normal: Rect {
                left: left as i32,
                top: top as i32,
                right: (left + norm_w) as i32,
                bottom: (top + norm_h) as i32,
            },
        };
    }

    let raw_w = i64::from(current_outer.width()).max(1);
    let raw_h = i64::from(current_outer.height()).max(1);
    let scaled_w = (raw_w * i64::from(dst_dpi) + i64::from(src_dpi / 2)) / i64::from(src_dpi);
    let scaled_h = (raw_h * i64::from(dst_dpi) + i64::from(src_dpi / 2)) / i64::from(src_dpi);

    let min_w = work_w.min(scale_px(320));
    let min_h = work_h.min(scale_px(240));
    let w = scaled_w.clamp(min_w, work_w);
    let h = scaled_h.clamp(min_h, work_h);

    let slack_x = (work_w - w).max(0);
    let slack_y = (work_h - h).max(0);
    let margin = scale_px(48).max(16);
    let step = scale_px(32).max(16);

    let usable_x = (slack_x - margin).max(0);
    let usable_y = (slack_y - margin).max(0);
    let max_steps = ((usable_x.min(usable_y)) / step).clamp(0, 8) as usize;
    let slot = if max_steps == 0 {
        0
    } else {
        cascade_slot % (max_steps + 1)
    };
    let offset_x = (margin + (slot as i64) * step).min(slack_x);
    let offset_y = (margin + (slot as i64) * step).min(slack_y);

    let left = i64::from(target_work.left) + offset_x;
    let top = i64::from(target_work.top) + offset_y;
    PhysicalReturnPlan::Normal {
        outer: Rect {
            left: left as i32,
            top: top as i32,
            right: (left + w) as i32,
            bottom: (top + h) as i32,
        },
    }
}

impl ConsoleTwinDisplays {
    pub(crate) fn open(connection: u64) -> Result<Self> {
        ensure!(
            in_active_console_session(),
            "console twin display requires the active interactive console session"
        );
        let interface = find_console_interface()?;
        let path = wide(&interface);
        // SAFETY: opens the verified Console Display control interface for sync IOCTLs.
        let control = Device(
            unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            }
            .context("open console twin display control handle")?,
        );
        let lease = ConsoleLease::open(&interface)?;
        let mut this = Self {
            connection,
            control,
            _lease: lease,
            tracker: DisplayTracker::new()?,
            confirmed_client: None,
            twin_offset: [0, 0],
            twin_devices: Vec::new(),
            active_count: 0,
            return_cascade_slot: 0,
            arrived_at: None,
            last_sdc: None,
        };
        let state = this.get_monitors()?;
        this.active_count = state.count;
        Ok(this)
    }

    pub(crate) fn offset(&self) -> [i32; 2] {
        self.twin_offset
    }

    pub(crate) fn active_monitor_count(&self) -> u32 {
        self.active_count
    }

    pub(crate) fn is_twin_device(&self, device: &[u16; 32]) -> bool {
        self.twin_devices.iter().any(|d| d == device)
    }

    pub(crate) fn next_cascade_slot(&mut self) -> usize {
        let slot = self.return_cascade_slot;
        self.return_cascade_slot = self.return_cascade_slot.wrapping_add(1);
        slot
    }

    /// Return `(rcWork, effective_dpi)` for `preferred_device` if that physical
    /// monitor is still active, otherwise fall back to the primary physical monitor.
    pub(crate) fn physical_return_target(
        &mut self,
        preferred_device: Option<&[u16; 32]>,
    ) -> Result<(Rect, u32)> {
        let _pixels = crate::native::PhysicalPixels::new()?;
        let displays = self.tracker.refresh()?;
        let mut primary: Option<(Rect, u32)> = None;
        let mut first_physical: Option<(Rect, u32)> = None;
        for display in &displays {
            let snap = display.snapshot()?;
            let area = crate::native::WorkArea::for_display(&snap)?;
            if self.is_twin_device(&area.device) {
                continue;
            }
            let dpi = snap.dpi[0].max(96);
            if preferred_device.is_some_and(|pref| *pref == area.device) {
                return Ok((area.work, dpi));
            }
            if snap.primary {
                primary = Some((area.work, dpi));
            }
            if first_physical.is_none() {
                first_physical = Some((area.work, dpi));
            }
        }
        primary
            .or(first_physical)
            .context("no active physical monitor available for return placement")
    }

    /// Check whether `device` is a currently active physical (non-twin) monitor
    /// and return its current `rcWork`.
    pub(crate) fn physical_work_for_device(&mut self, device: &[u16; 32]) -> Option<Rect> {
        if self.is_twin_device(device) {
            return None;
        }
        let _pixels = crate::native::PhysicalPixels::new().ok()?;
        let displays = self.tracker.refresh().ok()?;
        for display in &displays {
            let Ok(snap) = display.snapshot() else {
                continue;
            };
            let Ok(area) = crate::native::WorkArea::for_display(&snap) else {
                continue;
            };
            if area.device == *device {
                return Some(area.work);
            }
        }
        None
    }

    fn get_monitors(&self) -> Result<ConsoleMonitorsState> {
        let mut state = ConsoleMonitorsState::default();
        let mut returned = 0u32;
        // SAFETY: fixed-size output buffer matching driver's `ConsoleMonitorsState`.
        unsafe {
            DeviceIoControl(
                self.control.0,
                GET_MONITORS,
                None,
                0,
                Some((&raw mut state).cast()),
                size_of::<ConsoleMonitorsState>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .context("console twin display GetMonitors failed")?;
        ensure!(
            returned as usize == size_of::<ConsoleMonitorsState>()
                && state.version == 1
                && state.count <= MAX_PATHS as u32,
            "invalid console twin display state"
        );
        Ok(state)
    }

    fn set_monitors(&mut self, req: &ConsoleMonitors) -> Result<()> {
        let mut returned = 0u32;
        // SAFETY: fixed-size input buffer matching driver's `ConsoleMonitors`.
        unsafe {
            DeviceIoControl(
                self.control.0,
                SET_MONITORS,
                Some((req as *const ConsoleMonitors).cast()),
                size_of::<ConsoleMonitors>() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .context("console twin display SetMonitors failed")?;
        self.active_count = req.count;
        Ok(())
    }

    /// Synchronize coexisting virtual twin monitors to `client_monitors`,
    /// preserving all physical monitors untouched.
    ///
    /// Returns `Ok(true)` when displays changed, `Ok(false)` when already valid,
    /// or `Err(Error::StateChanged)` while Windows PnP/CCD settles asynchronously.
    pub(crate) fn apply(&mut self, client_monitors: &[WorkspaceMonitor]) -> Result<bool> {
        ensure!(
            (1..=MAX_PATHS).contains(&client_monitors.len()),
            "unsupported console twin monitor count: {}",
            client_monitors.len()
        );
        let _pixels = crate::native::PhysicalPixels::new()?;
        let tracker_changed = self.tracker.take_changed();

        // 1. Identify which active GDI monitors currently belong to our twin driver.
        let mut driver_state = self.get_monitors()?;
        let current_twin_devices = query_twin_gdi_devices(&driver_state);

        // 2. Gather current physical monitors (every active monitor NOT owned by our driver).
        let displays = self.tracker.refresh()?;
        let mut physical_rects = Vec::new();
        for display in &displays {
            let snap = display.snapshot()?;
            let area = crate::native::WorkArea::for_display(&snap)?;
            if !current_twin_devices.contains(&area.device) {
                physical_rects.push(snap.bounds);
            }
        }
        // Fast path: nothing changed and confirmed topology still holds.
        if !tracker_changed
            && self.confirmed_client.as_deref() == Some(client_monitors)
            && driver_state.count as usize == client_monitors.len()
            && self.twin_devices.len() == client_monitors.len()
        {
            return Ok(false);
        }

        // 3. Build desired driver monitor specs (width, height, 120Hz).
        let mut desired = ConsoleMonitors {
            version: 1,
            count: client_monitors.len() as u32,
            monitors: [ConsoleMonitorSpec::default(); MAX_PATHS],
        };
        for (dst, m) in desired.monitors.iter_mut().zip(client_monitors) {
            dst.width = (m.bounds[2] - m.bounds[0]) as u32;
            dst.height = (m.bounds[3] - m.bounds[1]) as u32;
            dst.refresh_rate = DEFAULT_REFRESH_HZ;
        }

        let specs_match = driver_state.count == desired.count
            && driver_state.monitors[..desired.count as usize]
                .iter()
                .zip(&desired.monitors[..desired.count as usize])
                .all(|(cur, want)| cur.spec == *want);
        let mut mutated = false;
        if !specs_match {
            self.set_monitors(&desired)?;
            self.confirmed_client = None;
            self.arrived_at = Some(Instant::now());
            self.last_sdc = None;
            driver_state = self.get_monitors()?;
            mutated = true;
        }

        // 4. Prefer adopting Windows CCD's native auto-extended placement when
        // it already matches every desired resolution, avoids physical overlap,
        // and preserves all relative client offsets (zero SetDisplayConfig call,
        // zero extra flash on physical monitors).
        let count = client_monitors.len();
        let active_twin_rects = query_active_twin_rects(&driver_state.monitors[..count]);
        let adopted_offset = active_twin_rects
            .as_deref()
            .and_then(|rects| adopt_existing_twin_offset(&physical_rects, client_monitors, rects));

        let offset = if let Some(adopted) = adopted_offset {
            self.arrived_at = None;
            adopted
        } else {
            // Give Windows PnP/CCD a brief grace window to auto-extend newly
            // arrived virtual monitor(s) before issuing an explicit SetDisplayConfig.
            if active_twin_rects.is_none()
                && self
                    .arrived_at
                    .is_some_and(|t| t.elapsed() < PNP_AUTO_EXTEND_WAIT)
            {
                bail!(anyremote_windows_control::Error::StateChanged);
            }
            compute_twin_offset(&physical_rects, client_monitors)?
        };

        let translated: Vec<WorkspaceMonitor> = client_monitors
            .iter()
            .map(|m| WorkspaceMonitor {
                bounds: [
                    m.bounds[0] + offset[0],
                    m.bounds[1] + offset[1],
                    m.bounds[2] + offset[0],
                    m.bounds[3] + offset[1],
                ],
                work: [
                    m.work[0] + offset[0],
                    m.work[1] + offset[1],
                    m.work[2] + offset[0],
                    m.work[3] + offset[1],
                ],
                dpi: m.dpi,
            })
            .collect();

        let allow_sdc = adopted_offset.is_none()
            && !self.last_sdc.as_ref().is_some_and(|(specs, off, at)| {
                *specs == desired && *off == offset && at.elapsed() < SDC_SETTLE_COOLDOWN
            });
        let (ccd_changed, sdc_called) =
            position_and_scale_twins(&driver_state.monitors[..count], &translated, allow_sdc)?;
        if sdc_called {
            self.last_sdc = Some((desired, offset, Instant::now()));
        }
        mutated |= ccd_changed;

        // 5. Verify native GDI bounds + DPI settled for every twin monitor.
        let twin_devices = query_twin_gdi_devices(&driver_state);
        if twin_devices.len() != count {
            bail!(anyremote_windows_control::Error::StateChanged);
        }
        let refreshed = self.tracker.refresh()?;
        let mut verified_snaps = Vec::with_capacity(count);
        for (idx, (dev_name, expected)) in twin_devices.iter().zip(&translated).enumerate() {
            let Some((snap, area)) = refreshed.iter().find_map(|d| {
                let s = d.snapshot().ok()?;
                let a = crate::native::WorkArea::for_display(&s).ok()?;
                (a.device == *dev_name).then_some((s, a))
            }) else {
                bail!(anyremote_windows_control::Error::StateChanged);
            };
            let b = snap.bounds;
            let expected_dpi = twin_effective_dpi(expected.dpi);
            if [b.left, b.top, b.right, b.bottom] != expected.bounds
                || snap.dpi != [expected_dpi, expected_dpi]
            {
                crate::diagnostic!(
                    "console twin[{idx}] awaiting settlement: bounds={:?} expected={:?} dpi={:?} expected_dpi={expected_dpi}",
                    [b.left, b.top, b.right, b.bottom],
                    expected.bounds,
                    snap.dpi
                );
                bail!(anyremote_windows_control::Error::StateChanged);
            }
            verified_snaps.push((snap, area, expected));
        }

        // 6. Apply exact work areas via SPI_SETWORKAREA on every twin monitor.
        for (snap, area, expected) in verified_snaps {
            let desired_work = Rect {
                left: expected.work[0],
                top: expected.work[1],
                right: expected.work[2],
                bottom: expected.work[3],
            };
            if area.work != desired_work {
                set_work_area(desired_work)?;
                let updated = crate::native::WorkArea::for_display(&snap)?;
                if updated.work != desired_work {
                    bail!(anyremote_windows_control::Error::StateChanged);
                }
                mutated = true;
            }
        }

        let _ = self.tracker.take_changed();
        let newly_confirmed = self.confirmed_client.as_deref() != Some(client_monitors);
        self.twin_offset = offset;
        self.twin_devices = twin_devices;
        self.confirmed_client = Some(client_monitors.to_vec());
        Ok(mutated || tracker_changed || newly_confirmed)
    }

    /// Safety net executed right before departing twin monitors: evacuate any
    /// remaining visible top-level windows still located on twin monitors onto
    /// the primary physical monitor via `plan_physical_return`.
    pub(crate) fn evacuate_remaining_twin_windows(&mut self) {
        if self.twin_devices.is_empty() {
            return;
        }
        let Ok((target_work, target_dpi)) = self.physical_return_target(None) else {
            return;
        };
        let _pixels = match crate::native::PhysicalPixels::new() {
            Ok(p) => p,
            Err(_) => return,
        };
        struct CollectCtx<'a> {
            twin_devices: &'a [[u16; 32]],
            found: Vec<(HWND, Rect, bool, u32)>,
        }
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: pointer points to stack-owned `CollectCtx` during `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut CollectCtx<'_>) };
            // SAFETY: read-only window visibility, ownership, cloaking, and monitor checks.
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.0.is_null()) {
                    return BOOL(1);
                }
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                if (ex & WS_EX_TOOLWINDOW.0) != 0 {
                    return BOOL(1);
                }
                let mut cloaked = 0u32;
                if DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
                .is_ok()
                    && cloaked != 0
                {
                    return BOOL(1);
                }
                let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
                if hmon.0.is_null() {
                    return BOOL(1);
                }
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                if !GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() {
                    return BOOL(1);
                }
                if !ctx.twin_devices.contains(&info.szDevice) {
                    return BOOL(1);
                }
                let mut rect = RECT::default();
                if GetWindowRect(hwnd, &mut rect).is_err()
                    || rect.right <= rect.left
                    || rect.bottom <= rect.top
                {
                    return BOOL(1);
                }
                let (mut dx, mut dy) = (96u32, 96u32);
                let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
                let maximized = IsZoomed(hwnd).as_bool();
                ctx.found
                    .push((hwnd, Rect::from(rect), maximized, dx.max(96)));
            }
            BOOL(1)
        }
        let mut ctx = CollectCtx {
            twin_devices: &self.twin_devices,
            found: Vec::new(),
        };
        // SAFETY: synchronous window enumeration using valid stack context pointer.
        let _ = unsafe { EnumWindows(Some(enum_proc), LPARAM(&raw mut ctx as isize)) };
        for (hwnd, outer, maximized, src_dpi) in ctx.found {
            let slot = self.next_cascade_slot();
            let plan =
                plan_physical_return(outer, maximized, src_dpi, target_work, target_dpi, slot);
            crate::diagnostic!(
                "evacuating remaining window hwnd={:?} from twin monitor before departure: {plan:?}",
                hwnd.0
            );
            apply_physical_return_async(hwnd, plan);
        }
    }

    /// Depart all virtual twin monitors back to `Count = 0` while keeping the
    /// driver handle and session lease alive so future mappings can re-arrive them.
    pub(crate) fn depart_monitors(&mut self) -> Result<()> {
        if self.active_count == 0 && self.twin_devices.is_empty() {
            return Ok(());
        }
        self.evacuate_remaining_twin_windows();
        let empty = ConsoleMonitors {
            version: 1,
            count: 0,
            monitors: [ConsoleMonitorSpec::default(); MAX_PATHS],
        };
        self.set_monitors(&empty)?;
        self.confirmed_client = None;
        self.twin_offset = [0, 0];
        self.twin_devices.clear();
        self.arrived_at = None;
        self.last_sdc = None;
        Ok(())
    }

    pub(crate) fn restore(&mut self) -> Result<()> {
        self.depart_monitors()
    }
}

pub(crate) fn apply_physical_return_async(hwnd: HWND, plan: PhysicalReturnPlan) {
    // SAFETY: asynchronous Win32 placement requests never block the host actor
    // even if a third-party application's message loop is temporarily busy.
    unsafe {
        match plan {
            PhysicalReturnPlan::Normal { outer } => {
                if IsZoomed(hwnd).as_bool() {
                    let _ = ShowWindowAsync(hwnd, SW_SHOWNORMAL);
                }
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    outer.left,
                    outer.top,
                    outer.width() as i32,
                    outer.height() as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                );
            }
            PhysicalReturnPlan::Maximized { normal } => {
                let _ = ShowWindowAsync(hwnd, SW_SHOWNORMAL);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    normal.left,
                    normal.top,
                    normal.width() as i32,
                    normal.height() as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                );
                let _ = ShowWindowAsync(hwnd, SW_SHOWMAXIMIZED);
            }
        }
    }
}

fn set_work_area(area: Rect) -> Result<()> {
    let mut rect = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    // SAFETY: SPI_SETWORKAREA updates the verified monitor's work area in memory only.
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&raw mut rect).cast()),
            Default::default(),
        )?;
    }
    Ok(())
}

fn query_display_config(
    flags: windows::Win32::Devices::Display::QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for _ in 0..4 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        // SAFETY: read-only CCD buffer size query.
        let err = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        ensure!(
            err == WIN32_ERROR(0),
            "GetDisplayConfigBufferSizes failed: {}",
            err.0
        );
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: buffers match queried lengths.
        let err = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if err == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        ensure!(
            err == WIN32_ERROR(0),
            "QueryDisplayConfig failed: {}",
            err.0
        );
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
    bail!(anyremote_windows_control::Error::StateChanged)
}

fn source_gdi_device_name(adapter: LUID, source_id: u32) -> Option<[u16; 32]> {
    let mut info = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: adapter,
            id: source_id,
        },
        viewGdiDeviceName: [0u16; 32],
    };
    // SAFETY: fixed-size `DISPLAYCONFIG_SOURCE_DEVICE_NAME` read-only query.
    let err = unsafe { DisplayConfigGetDeviceInfo(&mut info.header) };
    (err == 0 && info.viewGdiDeviceName[0] != 0).then_some(info.viewGdiDeviceName)
}

/// Map each arrived connector `0..state.count` to its active GDI device name
/// (`\\.\DISPLAYx`) using exact `(OsAdapterLuid, OsTargetId)` matching.
fn query_twin_gdi_devices(state: &ConsoleMonitorsState) -> Vec<[u16; 32]> {
    let count = state.count as usize;
    if count == 0 {
        return Vec::new();
    }
    let Ok((paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(count);
    for runtime in &state.monitors[..count] {
        let found = paths.iter().find_map(|p| {
            let tgt = &p.targetInfo;
            if tgt.adapterId.LowPart == runtime.adapter_luid_low
                && tgt.adapterId.HighPart == runtime.adapter_luid_high
                && tgt.id == runtime.target_id
            {
                source_gdi_device_name(p.sourceInfo.adapterId, p.sourceInfo.id)
            } else {
                None
            }
        });
        if let Some(name) = found {
            out.push(name);
        }
    }
    out
}

fn set_monitor_dpi_percent(adapter: LUID, source_id: u32, desired_percent: u32) -> Result<bool> {
    let mut get_req = DisplayConfigGetDpiScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE),
            size: size_of::<DisplayConfigGetDpiScale>() as u32,
            adapterId: adapter,
            id: source_id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    // SAFETY: standard CCD per-source DPI scale query struct.
    let err = unsafe { DisplayConfigGetDeviceInfo(&mut get_req.header) };
    ensure!(
        err == 0,
        "DisplayConfigGetDeviceInfo(GET_DPI_SCALE) failed: {err}"
    );
    let rec_idx = -get_req.min_scale_rel;
    let target_idx = STANDARD_PERCENT
        .iter()
        .position(|&p| p == desired_percent)
        .context("unsupported standard DPI percent")? as i32;
    let rel = (target_idx - rec_idx).clamp(get_req.min_scale_rel, get_req.max_scale_rel);
    if rel == get_req.cur_scale_rel {
        return Ok(false);
    }
    let set_req = DisplayConfigSetDpiScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE),
            size: size_of::<DisplayConfigSetDpiScale>() as u32,
            adapterId: adapter,
            id: source_id,
        },
        scale_rel: rel,
    };
    // SAFETY: sets per-source DPI scale exclusively for our twin virtual monitor source.
    let err = unsafe { DisplayConfigSetDeviceInfo(&set_req.header) };
    ensure!(
        err == 0,
        "DisplayConfigSetDeviceInfo(SET_DPI_SCALE) failed: {err}"
    );
    Ok(true)
}

/// Return the active CCD source rectangles for every runtime connector in
/// `runtimes` if and only if ALL connectors are currently active in CCD.
fn query_active_twin_rects(runtimes: &[ConsoleMonitorRuntime]) -> Option<Vec<Rect>> {
    if runtimes.is_empty() {
        return None;
    }
    let (paths, modes) = query_display_config(QDC_ONLY_ACTIVE_PATHS).ok()?;
    let mut rects = Vec::with_capacity(runtimes.len());
    for runtime in runtimes {
        let path = paths.iter().find(|p| {
            let tgt = &p.targetInfo;
            tgt.adapterId.LowPart == runtime.adapter_luid_low
                && tgt.adapterId.HighPart == runtime.adapter_luid_high
                && tgt.id == runtime.target_id
        })?;
        // SAFETY: reading `modeInfoIdx` on an active CCD path.
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        let mode = modes.get(src_idx as usize)?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        // SAFETY: `infoType == SOURCE` guarantees `Anonymous.sourceMode` is active.
        let sm = unsafe { mode.Anonymous.sourceMode };
        if sm.width == 0 || sm.height == 0 {
            return None;
        }
        rects.push(Rect {
            left: sm.position.x,
            top: sm.position.y,
            right: sm.position.x.checked_add(sm.width as i32)?,
            bottom: sm.position.y.checked_add(sm.height as i32)?,
        });
    }
    Some(rects)
}

/// Position and scale every twin virtual monitor in `runtimes` to `translated`
/// while leaving all active physical display paths untouched.
/// Returns `(mutated, sdc_called)`.
fn position_and_scale_twins(
    runtimes: &[ConsoleMonitorRuntime],
    translated: &[WorkspaceMonitor],
    allow_sdc: bool,
) -> Result<(bool, bool)> {
    let (paths, modes) = query_display_config(QDC_ALL_PATHS)?;
    let mut final_paths = Vec::new();
    let mut final_modes = Vec::new();
    let mut used_sources: HashSet<(u32, i32, u32)> = HashSet::new();

    let is_twin_target = |adapter: LUID, target_id: u32| -> bool {
        runtimes.iter().any(|r| {
            r.adapter_luid_low == adapter.LowPart
                && r.adapter_luid_high == adapter.HighPart
                && r.target_id == target_id
        })
    };

    // 1. Preserve every active physical (non-twin) path verbatim.
    for path in &paths {
        if (path.flags & DISPLAYCONFIG_PATH_ACTIVE) == 0 {
            continue;
        }
        if is_twin_target(path.targetInfo.adapterId, path.targetInfo.id) {
            continue;
        }
        let mut copy = *path;
        // SAFETY: reading the `modeInfoIdx` union variant on active CCD paths.
        let src_idx = unsafe { copy.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID && (src_idx as usize) < modes.len() {
            let new_idx = final_modes.len() as u32;
            final_modes.push(modes[src_idx as usize]);
            copy.sourceInfo.Anonymous.modeInfoIdx = new_idx;
        }
        // SAFETY: reading the `modeInfoIdx` union variant on active CCD paths.
        let tgt_idx = unsafe { copy.targetInfo.Anonymous.modeInfoIdx };
        if tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID && (tgt_idx as usize) < modes.len() {
            let new_idx = final_modes.len() as u32;
            final_modes.push(modes[tgt_idx as usize]);
            copy.targetInfo.Anonymous.modeInfoIdx = new_idx;
        }
        used_sources.insert((
            copy.sourceInfo.adapterId.LowPart,
            copy.sourceInfo.adapterId.HighPart,
            copy.sourceInfo.id,
        ));
        final_paths.push(copy);
    }

    // 2. Activate & position each twin virtual target at its exact translated bounds.
    let mut twin_sources = Vec::with_capacity(runtimes.len());
    let mut needs_sdc = false;
    for (runtime, desired) in runtimes.iter().zip(translated) {
        let mut chosen: Option<&DISPLAYCONFIG_PATH_INFO> = None;
        for path in &paths {
            let tgt = &path.targetInfo;
            if tgt.adapterId.LowPart == runtime.adapter_luid_low
                && tgt.adapterId.HighPart == runtime.adapter_luid_high
                && tgt.id == runtime.target_id
                && tgt.targetAvailable.as_bool()
            {
                let key = (
                    path.sourceInfo.adapterId.LowPart,
                    path.sourceInfo.adapterId.HighPart,
                    path.sourceInfo.id,
                );
                if !used_sources.contains(&key) {
                    chosen = Some(path);
                    if (path.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0 {
                        break;
                    }
                }
            }
        }
        let Some(path) = chosen else {
            // Newly arrived monitor has not yet surfaced in QDC_ALL_PATHS.
            bail!(anyremote_windows_control::Error::StateChanged);
        };

        let want_w = (desired.bounds[2] - desired.bounds[0]) as u32;
        let want_h = (desired.bounds[3] - desired.bounds[1]) as u32;
        let want_pos = POINTL {
            x: desired.bounds[0],
            y: desired.bounds[1],
        };

        // Check if this active twin path already has exact bounds & resolution.
        let already_matches = if (path.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0 {
            // SAFETY: active path `modeInfoIdx` indexes `modes`.
            let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            modes.get(src_idx as usize).is_some_and(|m| {
                if m.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    return false;
                }
                // SAFETY: `infoType == SOURCE` guarantees `Anonymous.sourceMode` is active.
                let sm = unsafe { m.Anonymous.sourceMode };
                sm.width == want_w
                    && sm.height == want_h
                    && sm.position.x == want_pos.x
                    && sm.position.y == want_pos.y
            })
        } else {
            false
        };
        if !already_matches {
            needs_sdc = true;
        }

        let mut copy = *path;
        copy.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        copy.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        let src_mode = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: copy.sourceInfo.id,
            adapterId: copy.sourceInfo.adapterId,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                    width: want_w,
                    height: want_h,
                    pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
                    position: want_pos,
                },
            },
        };
        copy.sourceInfo.Anonymous.modeInfoIdx = final_modes.len() as u32;
        final_modes.push(src_mode);
        used_sources.insert((
            copy.sourceInfo.adapterId.LowPart,
            copy.sourceInfo.adapterId.HighPart,
            copy.sourceInfo.id,
        ));
        twin_sources.push((
            copy.sourceInfo.adapterId,
            copy.sourceInfo.id,
            twin_scale_percent(desired.dpi),
        ));
        final_paths.push(copy);
    }

    let mut mutated = false;
    let mut sdc_called = false;
    if needs_sdc {
        if !allow_sdc {
            bail!(anyremote_windows_control::Error::StateChanged);
        }
        // SAFETY: applies verified paths + source modes leaving physical monitors intact.
        // Omit SDC_NO_OPTIMIZATION so Windows preserves unchanged physical monitor
        // pipelines without forcing a redundant hardware modeset/blank flash.
        let err = unsafe {
            SetDisplayConfig(
                Some(&final_paths),
                Some(&final_modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        ensure!(err == 0, "SetDisplayConfig for console twins failed: {err}");
        mutated = true;
        sdc_called = true;
    }

    for (adapter, source_id, percent) in twin_sources {
        mutated |= set_monitor_dpi_percent(adapter, source_id, percent)?;
    }

    Ok((mutated, sdc_called))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: i32, t: i32, r: i32, b: i32) -> Rect {
        Rect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn twin_offset_places_multi_monitor_and_negative_client_flush_right_without_overlap() {
        // Dual 4K physical workstation: [0,0,3840,2160] + [3840,0,7680,2160]
        let physical = [rect(0, 0, 3840, 2160), rect(3840, 0, 7680, 2160)];
        // Client with negative secondary monitor on left + Surface primary at (0,0)
        let client = [
            WorkspaceMonitor {
                bounds: [0, 0, 2880, 1920],
                work: [0, 0, 2880, 1824],
                dpi: 192,
            },
            WorkspaceMonitor {
                bounds: [-1920, 200, 0, 1280],
                work: [-1920, 200, 0, 1240],
                dpi: 96,
            },
        ];
        let offset = compute_twin_offset(&physical, &client).unwrap();
        // Leftmost client monitor (-1920, 200) lands flush against rightmost physical (7680, 0)
        assert_eq!(offset, [7680 + 1920, -200]);
        for m in &client {
            let shifted = rect(
                m.bounds[0] + offset[0],
                m.bounds[1] + offset[1],
                m.bounds[2] + offset[0],
                m.bounds[3] + offset[1],
            );
            for p in &physical {
                assert!(
                    shifted.left >= p.right || shifted.right <= p.left,
                    "twin {shifted:?} overlapped physical {p:?}"
                );
            }
        }
    }

    #[test]
    fn physical_return_planner_scales_dpi_clamps_oversized_and_cascades_cleanly() {
        // Host physical 1080p @ 100% (96 DPI), returning from Surface 2880x1920 @ 200% (192 DPI)
        let work = rect(0, 0, 1920, 1032);
        let normal_win = rect(7680 + 100, 100, 7680 + 1700, 1100); // 1600x1000 @ 192 DPI => 800x500 @ 96 DPI
        let p0 = plan_physical_return(normal_win, false, 192, work, 96, 0);
        let p1 = plan_physical_return(normal_win, false, 192, work, 96, 1);
        match (p0, p1) {
            (
                PhysicalReturnPlan::Normal { outer: r0 },
                PhysicalReturnPlan::Normal { outer: r1 },
            ) => {
                assert_eq!((r0.width(), r0.height()), (800, 500));
                assert_eq!((r0.left, r0.top), (48, 48));
                assert_eq!((r1.left, r1.top), (80, 80));
                assert!(r0.right <= work.right && r0.bottom <= work.bottom);
                assert!(r1.right <= work.right && r1.bottom <= work.bottom);
            }
            other => panic!("expected Normal return plans, got {other:?}"),
        }

        // Oversized window (e.g. 2800x1800 @ 96 DPI returning to 1920x1032 @ 96 DPI) clamps strictly inside work
        let huge = rect(7680, 0, 7680 + 2800, 1800);
        let clamped = plan_physical_return(huge, false, 96, work, 96, 3);
        assert_eq!(clamped, PhysicalReturnPlan::Normal { outer: work });

        // Maximized window returns as Maximized with sensible centered 75% normal rect inside work
        let max_plan =
            plan_physical_return(rect(7680, 0, 7680 + 2880, 1824), true, 192, work, 96, 0);
        match max_plan {
            PhysicalReturnPlan::Maximized { normal } => {
                assert!(normal.left >= work.left && normal.top >= work.top);
                assert!(normal.right <= work.right && normal.bottom <= work.bottom);
                assert_eq!(normal.width(), 1440);
                assert_eq!(normal.height(), 774);
            }
            other => panic!("expected Maximized return plan, got {other:?}"),
        }
    }

    #[test]
    fn adopt_existing_twin_offset_accepts_non_overlapping_ccd_placement_and_rejects_mismatches() {
        // Staggered dual-4K physical workstation: DISPLAY1 y=0, DISPLAY2 y=450
        let physical = [rect(0, 0, 3840, 2160), rect(3840, 450, 7680, 2610)];
        let surface = [WorkspaceMonitor {
            bounds: [0, 0, 2880, 1920],
            work: [0, 0, 2880, 1824],
            dpi: 192,
        }];

        // Windows CCD auto-extended Surface monitor at [7680, 0, 10560, 1920]
        assert_eq!(
            adopt_existing_twin_offset(&physical, &surface, &[rect(7680, 0, 10560, 1920)]),
            Some([7680, 0])
        );

        // Wrong resolution -> must fall back to SetDisplayConfig
        assert_eq!(
            adopt_existing_twin_offset(&physical, &surface, &[rect(7680, 0, 9600, 1080)]),
            None
        );

        // Overlapping physical DISPLAY2 -> rejected
        assert_eq!(
            adopt_existing_twin_offset(&physical, &surface, &[rect(7600, 0, 10480, 1920)]),
            None
        );

        // Empty physical slice or mismatched count -> rejected
        assert_eq!(
            adopt_existing_twin_offset(&[], &surface, &[rect(7680, 0, 10560, 1920)]),
            None
        );
        assert_eq!(adopt_existing_twin_offset(&physical, &surface, &[]), None);

        // Multi-monitor client preserving exact relative coordinates
        let dual_client = [
            WorkspaceMonitor {
                bounds: [0, 0, 2880, 1920],
                work: [0, 0, 2880, 1824],
                dpi: 192,
            },
            WorkspaceMonitor {
                bounds: [-1920, 200, 0, 1280],
                work: [-1920, 200, 0, 1240],
                dpi: 96,
            },
        ];
        assert_eq!(
            adopt_existing_twin_offset(
                &physical,
                &dual_client,
                &[rect(9600, 100, 12480, 2020), rect(7680, 300, 9600, 1380)]
            ),
            Some([9600, 100])
        );

        // Multi-monitor client with broken relative offset -> rejected
        assert_eq!(
            adopt_existing_twin_offset(
                &physical,
                &dual_client,
                &[rect(9600, 100, 12480, 2020), rect(7680, 0, 9600, 1080)]
            ),
            None
        );
    }
}
