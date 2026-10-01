//! Reversible positioning for native mouse input. Capturing an off-screen HWND
//! does not make screen coordinates outside the desktop injectable.
#![allow(dead_code)]

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
        MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            GetClientRect, GetWindowPlacement, GetWindowRect, GetWindowThreadProcessId, IsIconic,
            IsWindow, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
            WINDOWPLACEMENT,
        },
    },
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Geometry {
    pub window: Bounds,
    pub client: Bounds,
    pub monitor: Bounds,
    pub work_area: Bounds,
    pub dpi: u32,
    pub minimized: bool,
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
        })
    }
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
    last_managed: Bounds,
}
pub struct PlacementLease {
    hwnd: HWND,
    pid: u32,
    saved: Option<Saved>,
}
impl PlacementLease {
    pub fn new(hwnd: HWND, pid: u32) -> Self {
        Self {
            hwnd,
            pid,
            saved: None,
        }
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
        // A later local move belongs to the user. Preserve that newer position,
        // rather than restoring an obsolete location from the first adjustment.
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe { GetWindowPlacement(self.hwnd, &mut placement) }
            .context("save source placement")?;
        let keep_original = self
            .saved
            .as_ref()
            .is_some_and(|saved| saved.last_managed == before.window);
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
        let after = geometry(self.hwnd, self.pid)?;
        if keep_original {
            self.saved.as_mut().unwrap().last_managed = after.window;
        } else {
            self.saved = Some(Saved {
                placement,
                last_managed: after.window,
            });
        }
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
        if current.window != saved.last_managed || current.minimized {
            self.saved = None;
            return Ok(false);
        }
        unsafe { SetWindowPlacement(self.hwnd, &saved.placement) }
            .context("restore source placement")?;
        self.saved = None;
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
}
