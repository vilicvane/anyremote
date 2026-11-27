use super::*;
use windows::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    },
};

pub(super) fn captured(root: HWND, gui: &GUITHREADINFO, captures: [HWND; 2]) -> bool {
    gui.flags.contains(GUI_INMOVESIZE) && gui.hwndMoveSize == root && captures == [root, root]
}

fn limit(p: POINT, bounds: RECT) -> Result<POINT, Error> {
    if bounds.left >= bounds.right || bounds.top >= bounds.bottom {
        return Err(Error::OutsideTarget);
    }
    Ok(POINT {
        x: p.x.clamp(bounds.left, bounds.right - 1),
        y: p.y.clamp(bounds.top, bounds.bottom - 1),
    })
}

fn fit_axis(grip: i32, extent: u32, start: i32, end: i32, requested: i32) -> Result<i32, Error> {
    if grip < 0 || grip as u32 >= extent || start >= end {
        return Err(Error::OutsideTarget);
    }
    let first = i64::from(start) + i64::from(grip);
    let last = i64::from(end) - i64::from(extent) + i64::from(grip);
    // Reverse the limits for an oversized window: either edge can be
    // reached without making the already visible working area smaller.
    Ok(i64::from(requested).clamp(first.min(last), first.max(last)) as i32)
}

pub(super) fn reachable(
    requested: POINT,
    current: &WindowSnapshot,
    move_grip: Option<ClientPoint>,
) -> Result<POINT, Error> {
    // The caller holds DpiScope. Windows may clip the cursor while the root is
    // moving. The virtual desktop can also contain gaps between real monitors.
    let mut clip = RECT::default();
    // SAFETY: writes to one initialized local rectangle.
    unsafe { GetClipCursor(&mut clip) }.map_err(|e| Error::native("read cursor bounds", e))?;
    let mut point = limit(requested, clip)?;
    let monitor = match move_grip {
        // SAFETY: monitor lookup only, for the observed root of this gesture.
        Some(_) => unsafe { MonitorFromWindow(current.hwnd, MONITOR_DEFAULTTONEAREST) },
        // SAFETY: monitor lookup at a physical screen coordinate.
        None => unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) },
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the borrowed monitor is queried into a sized local output structure.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .ok()
        .map_err(|e| Error::native("read move/size monitor", e))?;
    if let Some(grip) = move_grip {
        point.x = fit_axis(
            grip.x,
            current.client.width(),
            info.rcWork.left,
            info.rcWork.right,
            point.x,
        )?;
        point.y = fit_axis(
            grip.y,
            current.client.height(),
            info.rcWork.top,
            info.rcWork.bottom,
            point.y,
        )?;
    }
    let bounds = RECT {
        left: clip.left.max(info.rcMonitor.left),
        top: clip.top.max(info.rcMonitor.top),
        right: clip.right.min(info.rcMonitor.right),
        bottom: clip.bottom.min(info.rcMonitor.bottom),
    };
    limit(point, bounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_keeps_the_whole_client_reachable_and_large_windows_can_pan() {
        // A source tab at x=138 should stay clickable after dragging the
        // title left by 270 pixels from x=965 (grip x=835).
        assert_eq!(fit_axis(835, 1113, 0, 1920, 695).unwrap(), 835);
        assert_eq!(fit_axis(835, 1113, 0, 1920, 940).unwrap(), 940);
        assert_eq!(fit_axis(60, 400, -1400, -200, 100).unwrap(), -540);
        assert_eq!(fit_axis(200, 1200, 0, 1000, -90).unwrap(), 0);
        assert_eq!(fit_axis(200, 1200, 0, 1000, 450).unwrap(), 200);
        assert_eq!(fit_axis(100, 1000, 0, 1000, 500).unwrap(), 100);
        assert!(fit_axis(-1, 100, 0, 1920, 42).is_err());
    }

    #[test]
    fn edges_and_return_path_use_physical_pixels_with_signed_monitor_origins() {
        let bounds = RECT {
            left: -320,
            top: -80,
            right: 140,
            bottom: 220,
        };
        for ((x, y), expected) in [
            ((0, 0), (0, 0)),
            ((i32::MIN, 40), (-320, 40)),
            ((-319, 40), (-319, 40)),
            ((140, 220), (139, 219)),
            ((6, -81), (6, -80)),
        ] {
            let p = limit(POINT { x, y }, bounds).unwrap();
            assert_eq!((p.x, p.y), expected);
        }
        assert!(limit(POINT::default(), RECT::default()).is_err());
    }

    #[test]
    fn both_capture_samples_and_the_native_loop_must_name_the_pressed_root() {
        let root = HWND(1usize as _);
        let other = HWND(2usize as _);
        let gui = GUITHREADINFO {
            flags: GUI_INMOVESIZE,
            hwndMoveSize: root,
            ..Default::default()
        };
        assert!(captured(root, &gui, [root, root]));
        assert!(!captured(root, &gui, [other, other]));
        assert!(!captured(root, &gui, [root, other]));
        assert!(!captured(root, &gui, [root, HWND::default()]));
        assert!(!captured(other, &gui, [other, other]));
        assert!(!captured(root, &GUITHREADINFO::default(), [root, root]));
    }
}
