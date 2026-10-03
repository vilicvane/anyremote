//! Reversible positioning for native mouse input. Capturing an off-screen HWND
//! does not make screen coordinates outside the desktop injectable.
#![allow(dead_code)]

use anyremote_probe::frame_limits::{MAX_DIMENSION, MAX_FRAME_BYTES};
use anyremote_probe::window_model::WindowMode;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            ERROR_SUCCESS, GetLastError, HWND, LPARAM, POINT, RECT, SetLastError, WPARAM,
        },
        Graphics::Gdi::{
            ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
            MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MONITORINFOEXW,
            MonitorFromPoint, MonitorFromWindow,
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
                GetDpiForWindow, GetSystemMetricsForDpi, GetWindowDpiAwarenessContext,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, w},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl From<RECT> for Bounds {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Geometry {
    pub window: Bounds,
    pub client: Bounds,
    pub monitor: Bounds,
    pub work_area: Bounds,
    pub dpi: u32,
    pub minimized: bool,
    pub maximized: bool,
    pub style: u32,
    pub ex_style: u32,
    pub dpi_awareness: i32,
}

pub fn validate(hwnd: HWND, pid: u32) -> Result<()> {
    let mut actual = 0;
    unsafe {
        ensure!(
            IsWindow(Some(hwnd)).as_bool(),
            "source window no longer exists"
        );
        GetWindowThreadProcessId(hwnd, Some(&mut actual));
    }
    ensure!(actual == pid && pid != 0, "source window process changed");
    Ok(())
}

pub fn geometry(hwnd: HWND, pid: u32) -> Result<Geometry> {
    validate(hwnd, pid)?;
    unsafe {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        GetWindowRect(hwnd, &mut outer)?;
        GetClientRect(hwnd, &mut client)?;
        let mut origin = POINT::default();
        ensure!(
            ClientToScreen(hwnd, &mut origin).as_bool(),
            "map client origin"
        );
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor
            )
            .as_bool(),
            "read target monitor"
        );
        Ok(Geometry {
            window: outer.into(),
            client: Bounds {
                left: origin.x,
                top: origin.y,
                right: origin.x + client.right,
                bottom: origin.y + client.bottom,
            },
            monitor: monitor.rcMonitor.into(),
            work_area: monitor.rcWork.into(),
            dpi: GetDpiForWindow(hwnd),
            minimized: IsIconic(hwnd).as_bool(),
            maximized: IsZoomed(hwnd).as_bool(),
            style: GetWindowLongPtrW(hwnd, GWL_STYLE) as u32,
            ex_style: GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32,
            dpi_awareness: GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd))
                .0,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportSpec {
    pub window_mode: WindowMode,
    pub physical_width: u32,
    pub physical_height: u32,
    pub client_dpi: u32,
    pub request_generation: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewportApplied {
    pub physical_width: u32,
    pub physical_height: u32,
    pub actual_dpi: u32,
    pub constrained: bool,
    pub dpi_mismatch: bool,
    pub detail: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct Monitor {
    pub handle: usize,
    pub name: String,
    pub monitor: Bounds,
    pub work_area: Bounds,
    pub dpi: u32,
}
struct DpiContext(DPI_AWARENESS_CONTEXT);
impl Drop for DpiContext {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
struct ProbeWindow(HWND);
impl Drop for ProbeWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    unsafe {
        (*(data.0 as *mut Vec<HMONITOR>)).push(monitor);
    }
    BOOL(1)
}

/// Query actual per-monitor DPI through a hidden PMv2 window. This does not
/// change display settings, focus, or the source APP's DPI awareness.
pub fn monitors() -> Result<Vec<Monitor>> {
    unsafe {
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        ensure!(
            !previous.0.is_null(),
            "enter PMv2 context for monitor query"
        );
        let _context = DpiContext(previous);
        let mut handles = Vec::<HMONITOR>::new();
        ensure!(
            EnumDisplayMonitors(
                None,
                None,
                Some(collect_monitor),
                LPARAM((&mut handles as *mut Vec<HMONITOR>) as isize)
            )
            .as_bool(),
            "enumerate active monitors"
        );
        let mut result = Vec::new();
        for handle in handles {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            ensure!(
                GetMonitorInfoW(handle, &mut info.monitorInfo).as_bool(),
                "read monitor details"
            );
            let area = info.monitorInfo.rcMonitor;
            let x =
                (i64::from(area.left) + (i64::from(area.right) - i64::from(area.left)) / 2) as i32;
            let y =
                (i64::from(area.top) + (i64::from(area.bottom) - i64::from(area.top)) / 2) as i32;
            let probe = ProbeWindow(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                x,
                y,
                1,
                1,
                None,
                None,
                None,
                None,
            )?);
            ensure!(
                MonitorFromWindow(probe.0, MONITOR_DEFAULTTONULL) == handle,
                "display topology changed during DPI query"
            );
            let dpi = GetDpiForWindow(probe.0);
            ensure!(dpi > 0, "monitor DPI query failed");
            let length = info
                .szDevice
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(info.szDevice.len());
            result.push(Monitor {
                handle: handle.0 as usize,
                name: String::from_utf16_lossy(&info.szDevice[..length]),
                monitor: area.into(),
                work_area: info.monitorInfo.rcWork.into(),
                dpi,
            });
        }
        ensure!(!result.is_empty(), "no active monitor");
        Ok(result)
    }
}

fn scaled_client(spec: &ViewportSpec, actual_dpi: u32) -> Result<[u32; 2]> {
    ensure!(
        spec.physical_width > 0
            && spec.physical_height > 0
            && (48..=768).contains(&spec.client_dpi)
            && actual_dpi > 0,
        "invalid viewport or source DPI"
    );
    let scale = |pixels: u32| -> Result<u32> {
        let value = (u64::from(pixels) * u64::from(actual_dpi) + u64::from(spec.client_dpi / 2))
            / u64::from(spec.client_dpi);
        u32::try_from(value.max(1)).context("scaled viewport exceeds integer limits")
    };
    Ok([scale(spec.physical_width)?, scale(spec.physical_height)?])
}

fn outer_for_client(before: &Geometry, size: [u32; 2]) -> Result<[i32; 2]> {
    // Custom WM_NCCALCSIZE implementations (e.g. Chromium) do not necessarily
    // use the caption/border implied by WS_CAPTION. Measure the actual native
    // margins at the current DPI instead of adding a second synthetic caption.
    let margin = [
        i64::from(before.window.right)
            - i64::from(before.window.left)
            - (i64::from(before.client.right) - i64::from(before.client.left)),
        i64::from(before.window.bottom)
            - i64::from(before.window.top)
            - (i64::from(before.client.bottom) - i64::from(before.client.top)),
    ];
    ensure!(
        margin.iter().all(|m| *m >= 0),
        "APP client exceeds its outer window"
    );
    Ok([
        i32::try_from(i64::from(size[0]) + margin[0])?,
        i32::try_from(i64::from(size[1]) + margin[1])?,
    ])
}

fn layout_area(g: &Geometry) -> Bounds {
    if !g.maximized {
        return g.work_area;
    }
    // Native maximized resize borders sit outside the monitor work area. The
    // actual client pixels must fit, not those invisible non-client margins.
    Bounds {
        left: g
            .work_area
            .left
            .saturating_sub((g.client.left - g.window.left).max(0)),
        top: g
            .work_area
            .top
            .saturating_sub((g.client.top - g.window.top).max(0)),
        right: g
            .work_area
            .right
            .saturating_add((g.window.right - g.client.right).max(0)),
        bottom: g
            .work_area
            .bottom
            .saturating_add((g.window.bottom - g.client.bottom).max(0)),
    }
}

fn track_limits(hwnd: HWND, dpi: u32) -> Result<MINMAXINFO> {
    unsafe {
        let mut info = MINMAXINFO {
            ptMinTrackSize: POINT {
                x: GetSystemMetricsForDpi(SM_CXMINTRACK, dpi),
                y: GetSystemMetricsForDpi(SM_CYMINTRACK, dpi),
            },
            ptMaxTrackSize: POINT {
                x: GetSystemMetricsForDpi(SM_CXMAXTRACK, dpi),
                y: GetSystemMetricsForDpi(SM_CYMAXTRACK, dpi),
            },
            ..Default::default()
        };
        SetLastError(ERROR_SUCCESS);
        let began = std::time::Instant::now();
        let reply = SendMessageTimeoutW(
            hwnd,
            WM_GETMINMAXINFO,
            WPARAM(0),
            LPARAM((&mut info as *mut MINMAXINFO) as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            // DPI transitions can keep the APP thread busy beyond 250 ms.
            // This is only a failure deadline; a reply returns immediately.
            2000,
            None,
        );
        ensure!(
            reply.0 != 0,
            "APP minimum/maximum size query failed: win32={}, elapsed_ms={}",
            GetLastError().0,
            began.elapsed().as_millis()
        );
        ensure!(
            info.ptMinTrackSize.x > 0
                && info.ptMinTrackSize.y > 0
                && info.ptMaxTrackSize.x >= info.ptMinTrackSize.x
                && info.ptMaxTrackSize.y >= info.ptMinTrackSize.y,
            "APP reports inconsistent track limits"
        );
        Ok(info)
    }
}

fn constrained_outer(
    desired: [i32; 2],
    minimum: [i32; 2],
    maximum: [i32; 2],
    work: Bounds,
    pixel_cap: [i32; 2],
) -> Result<[i32; 2]> {
    let available = [work.right - work.left, work.bottom - work.top];
    let mut result = [0; 2];
    for i in 0..2 {
        let upper = maximum[i].min(available[i]).min(pixel_cap[i]);
        ensure!(
            upper >= minimum[i] && minimum[i] > 0,
            "APP minimum size does not fit available work area or capture limit"
        );
        result[i] = desired[i].clamp(minimum[i], upper);
    }
    Ok(result)
}

/// Smallest translation that fits the entire native outer window. Never resize
/// implicitly: doing so would invalidate the client's displayed hit-test map.
pub fn fit_translation(window: Bounds, area: Bounds) -> Result<(i32, i32)> {
    let w = i64::from(window.right) - i64::from(window.left);
    let h = i64::from(window.bottom) - i64::from(window.top);
    let aw = i64::from(area.right) - i64::from(area.left);
    let ah = i64::from(area.bottom) - i64::from(area.top);
    ensure!(
        w > 0 && h > 0 && aw >= w && ah >= h,
        "window exceeds monitor work area; explicit size adaptation is required"
    );
    Ok((
        i64::from(window.left).clamp(i64::from(area.left), i64::from(area.right) - w) as i32,
        i64::from(window.top).clamp(i64::from(area.top), i64::from(area.bottom) - h) as i32,
    ))
}

struct Saved {
    placement: WINDOWPLACEMENT,
    original: Geometry,
    last_managed: Geometry,
}
pub struct PlacementLease {
    hwnd: HWND,
    pid: u32,
    saved: Option<Saved>,
    last_viewport: Option<(ViewportSpec, Geometry, ViewportApplied)>,
}
impl PlacementLease {
    pub fn invalidate_viewport(&mut self) {
        self.last_viewport = None;
    }
    pub fn new(hwnd: HWND, pid: u32) -> Self {
        Self {
            hwnd,
            pid,
            saved: None,
            last_viewport: None,
        }
    }

    fn save_before(&mut self, before: &Geometry) -> Result<()> {
        if self
            .saved
            .as_ref()
            .is_some_and(|saved| saved.last_managed == *before)
        {
            return Ok(());
        }
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(self.hwnd, &mut placement) }
            .context("save source placement")?;
        self.saved = Some(Saved {
            placement,
            original: before.clone(),
            last_managed: before.clone(),
        });
        Ok(())
    }

    fn record_managed(&mut self) -> Result<Geometry> {
        let after = geometry(self.hwnd, self.pid)?;
        if let Some(saved) = &mut self.saved {
            saved.last_managed = after.clone();
        }
        Ok(after)
    }

    /// Move onto a caller-selected, currently enumerated display while retaining
    /// the original placement. The display service must resolve identity afresh.
    pub fn move_to_monitor(&mut self, target: &Monitor) -> Result<Geometry> {
        let before = geometry(self.hwnd, self.pid)?;
        ensure!(!before.minimized, "source window is minimized");
        ensure!(
            monitors()?.iter().any(|m| m.name == target.name
                && m.handle == target.handle
                && m.monitor == target.monitor
                && m.dpi == target.dpi),
            "selected display changed"
        );
        self.save_before(&before)?;
        if before.maximized {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe {
                GetWindowPlacement(self.hwnd, &mut placement)?;
                placement.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                SetWindowPlacement(self.hwnd, &placement)?;
            }
            self.record_managed()?;
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                target.work_area.left,
                target.work_area.top,
                target.work_area.right - target.work_area.left,
                target.work_area.bottom - target.work_area.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
        }
        let after = self.record_managed()?;
        ensure!(
            after.monitor == target.monitor,
            "APP did not move to selected monitor"
        );
        Ok(after)
    }

    pub fn set_window_mode(&mut self, mode: WindowMode) -> Result<Geometry> {
        let current = geometry(self.hwnd, self.pid)?;
        let actual = if current.minimized {
            WindowMode::Minimized
        } else if current.maximized {
            WindowMode::Maximized
        } else {
            WindowMode::Normal
        };
        if actual == mode {
            return Ok(current);
        }
        self.save_before(&current)?;
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe {
            GetWindowPlacement(self.hwnd, &mut placement)?;
            placement.showCmd = match mode {
                WindowMode::Normal => SW_SHOWNOACTIVATE,
                WindowMode::Maximized => SW_SHOWMAXIMIZED,
                WindowMode::Minimized => SW_SHOWMINNOACTIVE,
            }
            .0 as u32;
            // Restoring a normal client must not inherit a previous maximize flag.
            if mode == WindowMode::Normal {
                placement.flags &= !WPF_RESTORETOMAXIMIZED;
            }
            SetWindowPlacement(self.hwnd, &placement)?;
        }
        self.record_managed()
    }

    pub fn apply_viewport(&mut self, spec: &ViewportSpec) -> Result<ViewportApplied> {
        self.set_window_mode(spec.window_mode)?;
        let mut current = geometry(self.hwnd, self.pid)?;
        ensure!(!current.minimized, "source window is minimized");
        if let Some((known, actual, result)) = &self.last_viewport
            && known == spec
            && *actual == current
        {
            return Ok(result.clone());
        }
        ensure!(
            spec.request_generation > 0,
            "viewport request generation must be nonzero"
        );
        let mut notes = Vec::new();
        if current.maximized && spec.window_mode != WindowMode::Maximized {
            self.save_before(&current)?;
            let mut normal = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe {
                GetWindowPlacement(self.hwnd, &mut normal)?;
                normal.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                SetWindowPlacement(self.hwnd, &normal)?;
            }
            current = self.record_managed()?;
            ensure!(
                !current.maximized && !current.minimized,
                "APP did not enter normal placement for viewport adaptation"
            );
            notes.push("temporarily restored maximized APP to its normal placement");
        }
        if current.dpi != spec.client_dpi
            && current.dpi_awareness == DPI_AWARENESS_PER_MONITOR_AWARE.0
        {
            let choices = monitors()?;
            if let Some(target) = choices
                .iter()
                .find(|monitor| monitor.dpi == spec.client_dpi)
            {
                let target_handle = HMONITOR(target.handle as *mut _);
                if unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) }
                    != target_handle
                {
                    self.save_before(&current)?;
                    // Move once onto the existing matching-DPI display. The APP
                    // handles its real WM_DPICHANGED; actual DPI is re-read below.
                    unsafe {
                        SetWindowPos(
                            self.hwnd,
                            None,
                            target.work_area.left,
                            target.work_area.top,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                        )?;
                    }
                    current = self.record_managed()?;
                    notes.push("moved to an existing monitor with the requested DPI");
                }
            } else {
                notes
                    .push("no existing monitor has the requested DPI; rendering at the source DPI");
            }
        } else if current.dpi != spec.client_dpi {
            notes.push("source APP is not per-monitor aware; rendering at its existing DPI");
        }
        // A real DPI transition can change custom non-client margins during
        // SetWindowPos itself. Permit one immediate correction using readback;
        // never retry on a timer or loop indefinitely against APP constraints.
        for _ in 0..2 {
            let desired = scaled_client(spec, current.dpi)?;
            let bounded_client = desired.map(|value| value.min(MAX_DIMENSION));
            let desired_outer = outer_for_client(&current, bounded_client)?;
            let cap_outer = outer_for_client(&current, [MAX_DIMENSION, MAX_DIMENSION])?;
            let limits = track_limits(self.hwnd, current.dpi)?;
            let outer = constrained_outer(
                desired_outer,
                [limits.ptMinTrackSize.x, limits.ptMinTrackSize.y],
                [limits.ptMaxTrackSize.x, limits.ptMaxTrackSize.y],
                layout_area(&current),
                cap_outer,
            )?;
            let expected = Bounds {
                left: current.window.left,
                top: current.window.top,
                right: current
                    .window
                    .left
                    .checked_add(outer[0])
                    .context("window x overflow")?,
                bottom: current
                    .window
                    .top
                    .checked_add(outer[1])
                    .context("window y overflow")?,
            };
            let (x, y) = fit_translation(expected, layout_area(&current))?;
            if x != current.window.left
                || y != current.window.top
                || outer[0] != current.window.right - current.window.left
                || outer[1] != current.window.bottom - current.window.top
            {
                self.save_before(&current)?;
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        None,
                        x,
                        y,
                        outer[0],
                        outer[1],
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    )?;
                }
                current = self.record_managed()?;
            } else {
                break;
            }
        }
        let desired = scaled_client(spec, current.dpi)?;
        let width = u32::try_from(current.client.right - current.client.left)?;
        let height = u32::try_from(current.client.bottom - current.client.top)?;
        ensure!(
            width > 0
                && height > 0
                && width <= MAX_DIMENSION
                && height <= MAX_DIMENSION
                && u64::from(width) * u64::from(height) * 4 <= MAX_FRAME_BYTES as u64,
            "APP actual client size exceeds capture limits"
        );
        let (fit_x, fit_y) = fit_translation(current.window, layout_area(&current))?;
        ensure!(
            fit_x == current.window.left && fit_y == current.window.top,
            "APP did not keep its native window inside the requested work area"
        );
        let constrained = [width, height] != desired;
        if constrained {
            notes.push("actual size is constrained by APP limits, work area, frame limit, or DPI transition");
        }
        if current.dpi != spec.client_dpi {
            notes.push("client scales actual source pixels; requested DPI was not synthesized");
        }
        if notes.is_empty() {
            notes.push("native client size and DPI match the requested viewport");
        }
        let result = ViewportApplied {
            physical_width: width,
            physical_height: height,
            actual_dpi: current.dpi,
            constrained,
            dpi_mismatch: current.dpi != spec.client_dpi,
            detail: notes.join("; "),
        };
        self.last_viewport = Some((*spec, current, result.clone()));
        Ok(result)
    }

    /// Only relocate when the requested source pixel has no real monitor. This
    /// also handles holes between monitors; a virtual bounding box is not enough.
    pub fn ensure_point_visible(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<bool> {
        let before = geometry(self.hwnd, self.pid)?;
        ensure!(!before.minimized, "source window is minimized");
        ensure!(
            before.client.right - before.client.left == width as i32
                && before.client.bottom - before.client.top == height as i32,
            "window size changed; wait for a fresh frame before input"
        );
        ensure!(
            x < width && y < height,
            "pointer exceeds captured client area"
        );
        let point = POINT {
            x: before.client.left + x as i32,
            y: before.client.top + y as i32,
        };
        if !unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) }
            .0
            .is_null()
        {
            return Ok(false);
        }
        self.fit()?;
        let after = geometry(self.hwnd, self.pid)?;
        ensure!(
            before.dpi == after.dpi
                && before.client.right - before.client.left
                    == after.client.right - after.client.left
                && before.client.bottom - before.client.top
                    == after.client.bottom - after.client.top,
            "window DPI or size changed while repositioning; wait for a fresh frame before input"
        );
        Ok(true)
    }

    pub fn fit(&mut self) -> Result<bool> {
        let before = geometry(self.hwnd, self.pid)?;
        ensure!(!before.minimized, "source window is minimized");
        let (x, y) = fit_translation(before.window, before.work_area)?;
        if x == before.window.left && y == before.window.top {
            return Ok(false);
        }
        self.save_before(&before)?;
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            )
        }
        .context("move source into monitor work area")?;
        let after = self.record_managed()?;
        ensure!(
            after.window.left == x && after.window.top == y,
            "source APP did not accept requested position"
        );
        Ok(true)
    }

    /// Call after releasing owned input. Do not overwrite a later local move.
    pub fn restore(&mut self) -> Result<bool> {
        let Some(saved) = self.saved.as_ref() else {
            return Ok(false);
        };
        let current = geometry(self.hwnd, self.pid)?;
        if current != saved.last_managed || current.minimized {
            self.saved = None;
            return Ok(false);
        }
        if current.dpi != saved.original.dpi
            && current.dpi_awareness == DPI_AWARENESS_PER_MONITOR_AWARE.0
        {
            let displays = monitors()?;
            let target = displays
                .iter()
                .find(|monitor| {
                    monitor.monitor == saved.original.monitor && monitor.dpi == saved.original.dpi
                })
                .context("original monitor/DPI is unavailable for restoration")?;
            // Change monitor before restoring the exact rectangle. Otherwise a
            // high-DPI minimum size can enlarge a partly off-screen old rectangle
            // enough to keep it on the high-DPI display, preventing WM_DPICHANGED.
            // The source APP still handles the genuine DPI transition itself.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    target.work_area.left,
                    target.work_area.top,
                    target.work_area.right - target.work_area.left,
                    target.work_area.bottom - target.work_area.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
            let transitioned = geometry(self.hwnd, self.pid)?;
            ensure!(
                transitioned.dpi == saved.original.dpi
                    && transitioned.monitor == saved.original.monitor,
                "APP could not return to the original monitor/DPI before placement restoration"
            );
        }
        unsafe { SetWindowPlacement(self.hwnd, &saved.placement) }
            .context("restore source placement")?;
        // Geometry and showCmd alone do not prove the window is visible. Some
        // APP transitions restore the rectangle while leaving WS_VISIBLE clear.
        // We already verified that no later local change superseded this lease.
        let was_visible = saved.original.style & WS_VISIBLE.0 != 0;
        if unsafe { IsWindowVisible(self.hwnd).as_bool() } != was_visible {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE
                        | SWP_NOSIZE
                        | SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | if was_visible {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        },
                )
            }?;
        }
        let restored = geometry(self.hwnd, self.pid)?;
        ensure!(
            restored.window == saved.original.window
                && restored.client == saved.original.client
                && restored.dpi == saved.original.dpi
                && restored.minimized == saved.original.minimized
                && restored.maximized == saved.original.maximized
                && (restored.style & WS_VISIBLE.0 != 0) == was_visible,
            "native placement restoration did not reproduce original geometry/DPI"
        );
        self.saved = None;
        self.last_viewport = None;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn b(l: i32, t: i32, r: i32, d: i32) -> Bounds {
        Bounds {
            left: l,
            top: t,
            right: r,
            bottom: d,
        }
    }
    #[test]
    fn fit_right_and_bottom_without_resize() {
        assert_eq!(
            fit_translation(b(700, 500, 1460, 1020), b(0, 0, 1024, 728)).unwrap(),
            (264, 208)
        );
    }
    #[test]
    fn valid_negative_monitor_coordinates_are_preserved() {
        assert_eq!(
            fit_translation(b(-1600, 40, -800, 640), b(-1920, 0, 0, 1040)).unwrap(),
            (-1600, 40)
        );
    }
    #[test]
    fn too_large_is_explicitly_rejected() {
        assert!(fit_translation(b(0, 0, 1500, 900), b(0, 0, 1024, 728)).is_err());
    }
    #[test]
    fn left_edge_requires_only_smallest_translation() {
        assert_eq!(
            fit_translation(b(-5, 40, 795, 640), b(0, 0, 1024, 728)).unwrap(),
            (0, 40)
        );
    }
    #[test]
    fn full_width_maximized_client_allows_native_invisible_borders() {
        // Edge at 200%: its maximized outer frame extends 13 px beyond the
        // work area, while every captured client pixel remains inside it.
        let g = Geometry {
            window: b(-13, -13, 3853, 1924),
            client: b(0, 0, 3840, 1911),
            monitor: b(0, 0, 3840, 2160),
            work_area: b(0, 0, 3840, 2064),
            dpi: 192,
            minimized: false,
            maximized: true,
            style: WS_OVERLAPPEDWINDOW.0,
            ex_style: 0,
            dpi_awareness: DPI_AWARENESS_PER_MONITOR_AWARE.0,
        };
        assert!(fit_translation(g.window, g.work_area).is_err());
        assert_eq!(
            fit_translation(g.window, layout_area(&g)).unwrap(),
            (-13, -13)
        );
        let normal = Geometry {
            maximized: false,
            ..g
        };
        assert!(fit_translation(normal.window, layout_area(&normal)).is_err());
    }
    #[test]
    fn preserves_dip_extent_when_client_and_source_dpi_differ() {
        let spec = ViewportSpec {
            window_mode: WindowMode::Normal,
            physical_width: 1200,
            physical_height: 900,
            client_dpi: 144,
            request_generation: 1,
        };
        assert_eq!(scaled_client(&spec, 96).unwrap(), [800, 600]);
        assert_eq!(scaled_client(&spec, 144).unwrap(), [1200, 900]);
        assert_eq!(
            scaled_client(
                &ViewportSpec {
                    physical_width: 1,
                    ..spec
                },
                96
            )
            .unwrap(),
            [1, 600]
        );
        assert!(
            scaled_client(
                &ViewportSpec {
                    client_dpi: 0,
                    ..spec
                },
                96
            )
            .is_err()
        );
    }
    #[test]
    fn app_minimum_and_work_area_constrain_both_resize_directions() {
        let work = b(-1920, 0, 0, 1040);
        assert_eq!(
            constrained_outer([200, 100], [496, 319], [4096, 4096], work, [2064, 2087]).unwrap(),
            [496, 319]
        );
        assert_eq!(
            constrained_outer([2500, 1400], [496, 319], [4096, 4096], work, [2064, 2087]).unwrap(),
            [1920, 1040]
        );
        assert!(
            constrained_outer([1200, 900], [496, 1100], [4096, 4096], work, [2064, 2087]).is_err()
        );
    }
    #[test]
    fn protocol_pixel_cap_wins_even_when_monitor_and_app_allow_more() {
        assert_eq!(
            constrained_outer(
                [3500, 2500],
                [496, 319],
                [5000, 5000],
                b(0, 0, 3840, 2160),
                [2064, 2087]
            )
            .unwrap(),
            [2064, 2087]
        );
    }
}
