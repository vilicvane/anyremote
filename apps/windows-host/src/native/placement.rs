//! A captured work area and one explicit, owned viewport placement intent.
//! Planning never writes. Execution revalidates that exact intent; APP constraints
//! are measured by the caller rather than retried as if they were stale chrome.

use anyhow::{Context, Result, ensure};
use anyremote_windows_control::{DisplaySnapshot, Rect, TrackedWindow, WindowId, WindowSnapshot};
use windows::Win32::{
    Foundation::RECT,
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
        },
    },
    UI::{
        HiDpi::GetSystemMetricsForDpi,
        WindowsAndMessaging::{
            SM_CXBORDER, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYBORDER, SM_CYSIZEFRAME,
            SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetWindowPos,
        },
    },
};

/// Native monitor identity plus its usable desktop area. The handle is borrowed,
/// not an authority token; a fresh exact comparison is required before writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkArea {
    monitor: usize,
    pub(crate) device: [u16; 32],
    pub(crate) bounds: Rect,
    pub(crate) work: Rect,
}

impl WorkArea {
    pub(crate) fn for_rect(rect: Rect) -> Result<Self> {
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
        let _pixels = super::PhysicalPixels::new()?;
        let rect = windows::Win32::Foundation::RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        // SAFETY: read the monitor with the largest intersection with this physical outer rect.
        Self::read(unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) })
    }

    fn read(monitor: HMONITOR) -> Result<Self> {
        let _pixels = super::PhysicalPixels::new()?;
        ensure!(!monitor.0.is_null(), "window has no monitor");
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: the borrowed monitor is queried into correctly sized local storage.
        unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo).ok()? };
        let bounds: Rect = info.monitorInfo.rcMonitor.into();
        let work: Rect = info.monitorInfo.rcWork.into();
        ensure!(
            work.width() > 0
                && work.height() > 0
                && work.left >= bounds.left
                && work.top >= bounds.top
                && work.right <= bounds.right
                && work.bottom <= bounds.bottom,
            "invalid monitor work area"
        );
        Ok(Self {
            monitor: monitor.0 as usize,
            device: info.szDevice,
            bounds,
            work,
        })
    }

    pub(crate) fn for_window(target: &TrackedWindow) -> Result<Self> {
        target.validate()?;
        // SAFETY: a read-only monitor lookup for the retained target.
        let area =
            Self::read(unsafe { MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST) })?;
        target.validate()?;
        Ok(area)
    }

    /// Select only the already assigned display, never a nearest-monitor fallback.
    pub(crate) fn for_display(display: &DisplaySnapshot) -> Result<Self> {
        let area = Self::read(display.monitor)?;
        let end = area
            .device
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(area.device.len());
        ensure!(
            area.bounds == display.bounds
                && String::from_utf16(&area.device[..end])? == display.device_name,
            "assigned display identity changed"
        );
        Ok(area)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let current = Self::read(HMONITOR(self.monitor as *mut _))
            .map_err(|_| anyremote_windows_control::Error::StateChanged)?;
        ensure!(
            current == *self,
            anyremote_windows_control::Error::StateChanged
        );
        Ok(())
    }
}

fn resize_frame_border_limit(dpi: u32) -> [i32; 2] {
    let dpi = dpi.max(96);
    // SAFETY: read-only system metric queries parameterized by explicit DPI.
    let (cx_frame, cy_frame, padded, cx_border, cy_border) = unsafe {
        (
            GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi).max(0),
            GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi).max(0),
            GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi).max(0),
            GetSystemMetricsForDpi(SM_CXBORDER, dpi).max(0),
            GetSystemMetricsForDpi(SM_CYBORDER, dpi).max(0),
        )
    };
    [
        cx_frame.saturating_add(padded).saturating_add(cx_border),
        cy_frame.saturating_add(padded).saturating_add(cy_border),
    ]
}

/// Expand `fit` by a visible window's thin non-client resize-border overhang so
/// snapped full-height/edge windows keep their client area (and any top system
/// title bar) inside `fit` without clipping client extent.
///
/// On Windows 11 at high DPI (>96 DPI), disabling rounded corners on a captured
/// remote window (`DWMWCP_DONOTROUND`) shrinks `DWMWA_EXTENDED_FRAME_BOUNDS`'s
/// invisible inset (e.g. from 11px to 7px at 192 DPI) even though the window's
/// Win32 non-client resize border stays full thickness (13px). Because
/// AnyRemote streams and interacts strictly with `client`, allowing left, right,
/// and bottom resize-frame overhang up to the DPI's system frame border keeps
/// `client` inside `fit` without clamping snapped full-height extents.
pub(crate) fn fit_for_invisible_frame(before: &WindowSnapshot, fit: Rect) -> Rect {
    if !before.visible || before.minimized || before.maximized {
        return fit;
    }
    let mut bounds = RECT::default();
    // SAFETY: local output RECT; DWMWA_EXTENDED_FRAME_BOUNDS is a read-only
    // query of the visible frame for this tracked HWND in physical pixels.
    let extended = unsafe {
        DwmGetWindowAttribute(
            before.hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut bounds).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .ok()
    .map(move |()| Rect::from(bounds));
    let content = crate::window_frame::root_content_rect(before);
    expand_fit_for_frame(
        before.window,
        content,
        extended,
        resize_frame_border_limit(before.dpi),
        fit,
    )
}

fn expand_fit_for_frame(
    window: Rect,
    client: Rect,
    extended: Option<Rect>,
    frame_limit: [i32; 2],
    fit: Rect,
) -> Rect {
    if client.left < window.left
        || client.top < window.top
        || client.right > window.right
        || client.bottom > window.bottom
    {
        return fit;
    }
    let nc_left = client.left - window.left;
    let nc_top = client.top - window.top;
    let nc_right = window.right - client.right;
    let nc_bottom = window.bottom - client.bottom;
    let [inv_left, inv_top, inv_right, inv_bottom] = extended
        .filter(|ext| {
            ext.width() > 0
                && ext.height() > 0
                && ext.left >= window.left
                && ext.top >= window.top
                && ext.right <= window.right
                && ext.bottom <= window.bottom
        })
        .map(|ext| {
            [
                (ext.left - window.left).max(0),
                (ext.top - window.top).max(0),
                (window.right - ext.right).max(0),
                (window.bottom - ext.bottom).max(0),
            ]
        })
        .unwrap_or([0; 4]);
    let max_x = frame_limit[0].max(0);
    let max_y = frame_limit[1].max(0);
    // Bound every edge by the actual non-client inset so `client` is always
    // guaranteed to remain inside `fit`. Keep `top` bounded strictly to the
    // invisible DWM inset so standard system title bars stay inside `fit`.
    let expand_left = inv_left.max(nc_left.min(max_x)).min(nc_left);
    let expand_top = inv_top.min(nc_top);
    let expand_right = inv_right.max(nc_right.min(max_x)).min(nc_right);
    let expand_bottom = inv_bottom.max(nc_bottom.min(max_y)).min(nc_bottom);
    Rect {
        left: fit.left.saturating_sub(expand_left),
        top: fit.top.saturating_sub(expand_top),
        right: fit.right.saturating_add(expand_right),
        bottom: fit.bottom.saturating_add(expand_bottom),
    }
}

/// Fit a positive outer extent inside rcWork, moving the proposed anchor only
/// as far as necessary. All differences use i64, including negative monitors.
pub(crate) fn fit_outer_rect(anchor: [i64; 2], extent: [i32; 2], work: Rect) -> Result<Rect> {
    fn axis(anchor: i64, extent: i32, low: i32, high: i32) -> Result<(i32, i32)> {
        let available = i64::from(high) - i64::from(low);
        ensure!(
            extent > 0 && available > 0,
            "invalid placement extent/work area"
        );
        let extent = i64::from(extent).min(available);
        let start = anchor.clamp(i64::from(low), i64::from(high) - extent);
        Ok((i32::try_from(start)?, i32::try_from(start + extent)?))
    }
    let (left, right) = axis(anchor[0], extent[0], work.left, work.right)?;
    let (top, bottom) = axis(anchor[1], extent[1], work.top, work.bottom)?;
    Ok(Rect {
        left,
        top,
        right,
        bottom,
    })
}

/// Only source-local facts fence a queued write; an unrelated catalog event or
/// foreground change is not permission to recompute this window's intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Before {
    id: WindowId,
    hwnd: usize,
    pid: u32,
    thread: u32,
    owner: Option<usize>,
    window: Rect,
    client: Rect,
    dpi: u32,
    visible: bool,
    enabled: bool,
    minimized: bool,
    maximized: bool,
    position: u64,
    layout: u64,
}
impl From<&WindowSnapshot> for Before {
    fn from(value: &WindowSnapshot) -> Self {
        Self {
            id: value.id,
            hwnd: value.hwnd.0 as usize,
            pid: value.pid,
            thread: value.thread_id,
            owner: value.owner.map(|owner| owner.0 as usize),
            window: value.window,
            client: value.client,
            dpi: value.dpi,
            visible: value.visible,
            enabled: value.enabled,
            minimized: value.minimized,
            maximized: value.maximized,
            position: value.position_revision,
            layout: value.layout_revision,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ResizePlan {
    before: Before,
    offscreen_press: Option<[i32; 2]>,
    pub(crate) area: WorkArea,
    pub(crate) fit: Rect,
    pub(crate) requested: [u32; 2],
    pub(crate) client: [u32; 2],
    pub(crate) outer: Rect,
}

/// Validation failed before SetWindowPos was entered. This proof allows the
/// caller to cancel its queued placement intent; only a transient inner error
/// may be reobserved, and the original placement lease must still match.
#[derive(Debug)]
pub(crate) struct ResizeNotApplied(pub(crate) anyhow::Error);

impl std::fmt::Display for ResizeNotApplied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "viewport placement was not applied: {}", self.0)
    }
}

impl std::error::Error for ResizeNotApplied {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl ResizePlan {
    pub(crate) fn translation(
        before: &WindowSnapshot,
        area: WorkArea,
        outer: Rect,
    ) -> Result<Self> {
        let content = crate::window_frame::root_content_rect(before);
        let size = [content.width(), content.height()];
        ensure!(
            before.window.width() == outer.width()
                && before.window.height() == outer.height()
                && size.iter().all(|n| *n > 0),
            "window translation must preserve the native extent"
        );
        Ok(Self {
            before: before.into(),
            offscreen_press: None,
            fit: area.work,
            area,
            requested: size,
            client: size,
            outer,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(
        before: &WindowSnapshot,
        requested: [u32; 2],
        area: WorkArea,
    ) -> Result<Self> {
        Self::fit_to(before, requested, area, area.work)
    }

    pub(crate) fn fit_to(
        before: &WindowSnapshot,
        requested: [u32; 2],
        area: WorkArea,
        fit: Rect,
    ) -> Result<Self> {
        ensure!(
            !before.minimized && !before.maximized,
            "viewport placement requires normal window mode"
        );
        ensure!(
            requested.iter().all(|n| (64..=8192).contains(n)),
            "client size must be 64..=8192 physical pixels"
        );
        let outer = before.window;
        let client = crate::window_frame::root_content_rect(before);
        ensure!(
            outer.width() > 0
                && outer.height() > 0
                && client.width() > 0
                && client.height() > 0
                && client.left >= outer.left
                && client.top >= outer.top
                && client.right <= outer.right
                && client.bottom <= outer.bottom,
            "invalid observed non-client geometry"
        );
        let margins = [
            outer.width() - client.width(),
            outer.height() - client.height(),
        ];
        let desired = super::client_outer_extent(before, requested)?;
        let outer = fit_outer_rect([i64::from(outer.left), i64::from(outer.top)], desired, fit)?;
        let client = [
            outer
                .width()
                .checked_sub(margins[0])
                .filter(|n| *n > 0)
                .context("work area cannot contain window frame")?,
            outer
                .height()
                .checked_sub(margins[1])
                .filter(|n| *n > 0)
                .context("work area cannot contain window frame")?,
        ];
        Ok(Self {
            before: before.into(),
            offscreen_press: None,
            area,
            fit,
            requested,
            client,
            outer,
        })
    }

    pub(crate) fn matches_before(&self, actual: &WindowSnapshot) -> bool {
        self.before == Before::from(actual)
    }

    /// A read-only layout binds geometry and window mode, independent of focus changes.
    pub(crate) fn matches_observed_geometry(&self, actual: &WindowSnapshot) -> bool {
        self.before.id == actual.id
            && self.before.window == actual.window
            && self.before.client == actual.client
            && self.before.dpi == actual.dpi
            && self.before.maximized == actual.maximized
            && self.before.position == actual.position_revision
            && self.before.layout == actual.layout_revision
    }

    /// An explicit, unwritten press may translate the original window at its
    /// current size. For an oversized axis expose the requested pixel itself.
    pub(crate) fn for_offscreen_press(
        before: &WindowSnapshot,
        point: anyremote_windows_control::ClientPoint,
        area: WorkArea,
    ) -> Result<Self> {
        ensure!(
            before.visible && before.enabled && !before.minimized && !before.maximized,
            "press recovery requires a normal enabled window"
        );
        let screen = [
            before
                .client
                .left
                .checked_add(point.x)
                .context("invalid press x")?,
            before
                .client
                .top
                .checked_add(point.y)
                .context("invalid press y")?,
        ];
        ensure!(
            before.client.contains(screen[0], screen[1]),
            "press left the client"
        );
        verify_offscreen_press(screen)?;
        let outer = translated_for_press(before.window, screen, area.work)?;
        let size = [before.client.width(), before.client.height()];
        Ok(Self {
            before: before.into(),
            offscreen_press: Some(screen),
            fit: area.work,
            area,
            requested: size,
            client: size,
            outer,
        })
    }

    pub(crate) fn is_noop(&self) -> bool {
        self.before.window == self.outer
    }
}

fn translated_for_press(outer: Rect, point: [i32; 2], work: Rect) -> Result<Rect> {
    ensure!(outer.contains(point[0], point[1]), "press left the window");
    fn axis(low: i32, high: i32, point: i32, start: i32, end: i32) -> Result<(i32, i32)> {
        ensure!(start < end, "empty work area");
        let (low, high, point, start, end) = (
            i64::from(low),
            i64::from(high),
            i64::from(point),
            i64::from(start),
            i64::from(end),
        );
        let extent = high - low;
        let origin = if extent <= end - start {
            low.clamp(start, end - extent)
        } else {
            low + (point.clamp(start, end - 1) - point)
        };
        Ok((i32::try_from(origin)?, i32::try_from(origin + extent)?))
    }
    let (left, right) = axis(outer.left, outer.right, point[0], work.left, work.right)?;
    let (top, bottom) = axis(outer.top, outer.bottom, point[1], work.top, work.bottom)?;
    Ok(Rect {
        left,
        top,
        right,
        bottom,
    })
}

fn verify_offscreen_press([x, y]: [i32; 2]) -> Result<()> {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint},
    };
    let _pixels = super::PhysicalPixels::new()?;
    ensure!(
        // SAFETY: value-only lookup on the current physical display topology.
        unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) }
            .0
            .is_null(),
        "press point is now on a display"
    );
    Ok(())
}

/// Caller owns cancellation/authorization and the plan before entering this
/// synchronous write. A returned error never proves that a native write did not
/// occur; the worker must preserve the caller's placement cleanup obligation.
pub(crate) fn apply_resize_plan(target: &TrackedWindow, plan: &ResizePlan) -> Result<()> {
    let prepare = || -> Result<[i32; 2]> {
        plan.area.validate()?;
        if let Some(point) = plan.offscreen_press {
            verify_offscreen_press(point)?;
        }
        let size = [
            i32::try_from(plan.outer.width())?,
            i32::try_from(plan.outer.height())?,
        ];
        // SAFETY: queries the retained target; no fallback to a different display is accepted.
        let monitor = unsafe { MonitorFromWindow(target.hwnd(), MONITOR_DEFAULTTONEAREST) };
        ensure!(
            monitor.0 as usize == plan.area.monitor,
            anyremote_windows_control::Error::StateChanged
        );
        ensure!(
            plan.matches_before(&target.snapshot()?),
            anyremote_windows_control::Error::StateChanged
        );
        Ok(size)
    };
    let size = prepare().map_err(ResizeNotApplied)?;
    let rect = plan.outer;
    let mut flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER;
    if plan.offscreen_press.is_some() {
        flags |= windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE;
    }
    // SAFETY: exact retained HWND and captured work area were revalidated. Only
    // this plan's explicit rectangle is written, without activation or z-order changes.
    unsafe {
        SetWindowPos(
            target.hwnd(),
            None,
            rect.left,
            rect.top,
            size[0],
            size[1],
            flags,
        )
    }
    .context("apply planned viewport placement")
}

#[cfg(test)]
mod tests;
