//! The selected remote desktop fills the local monitor containing the launcher.
use super::*;

#[derive(Clone, Copy, Default)]
pub(super) enum DesktopMode {
    #[default]
    Inactive,
    Windowed,
    Fullscreen {
        monitor: HMONITOR,
        decorations: WINDOW_STYLE,
    },
}

impl DesktopMode {
    pub(super) fn is_fullscreen(self) -> bool {
        matches!(self, Self::Fullscreen { .. })
    }
}

const DECORATIONS: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_OVERLAPPEDWINDOW.0);

fn style(hwnd: HWND) -> WINDOW_STYLE {
    // SAFETY: the caller owns this top-level HWND on its GUI thread.
    WINDOW_STYLE(unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32)
}

fn set_decorations(hwnd: HWND, bits: WINDOW_STYLE) -> Result<()> {
    let old = style(hwnd);
    let new = (old & !DECORATIONS) | bits;
    // SAFETY: this live top-level HWND has a nonzero style. Preserve native
    // visibility and minimize state; change only decorations on this root.
    if old != new && unsafe { SetWindowLongW(hwnd, GWL_STYLE, new.0 as i32) } == 0 {
        return Err(windows::core::Error::from_thread().into());
    }
    Ok(())
}

pub(super) fn refit(hwnd: HWND, frame_changed: bool) -> Result<()> {
    let state = current();
    let DesktopMode::Fullscreen {
        monitor,
        decorations,
    } = state.desktop.get()
    else {
        return Ok(());
    };
    // SetWindowPos can synchronously deliver both a cross-monitor DPI change
    // and WM_SIZE. The outer operation already has the final physical bounds.
    if state.exact_video_resize.get() {
        return Ok(());
    }
    let screen = match monitor_details(monitor) {
        Ok(info) => info.rcMonitor,
        Err(_) => {
            // SAFETY: the selected display may have been unplugged. Bind the
            // fullscreen window to the nearest remaining local display.
            let nearest = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let info = monitor_details(nearest)?;
            state.desktop.set(DesktopMode::Fullscreen {
                monitor: nearest,
                decorations,
            });
            info.rcMonitor
        }
    };
    let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
    if frame_changed {
        flags |= SWP_FRAMECHANGED;
    }
    // SAFETY: all geometry is in PMv2 screen pixels and belongs to the
    // current GUI thread. Leave iconic windows minimized until user restore.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            if !frame_changed {
                return Ok(());
            }
            flags |= SWP_NOMOVE | SWP_NOSIZE;
        } else if !frame_changed {
            let mut bounds = RECT::default();
            GetWindowRect(hwnd, &mut bounds)?;
            if bounds == screen {
                return Ok(());
            }
        }
        state.exact_video_resize.set(true);
        let result = SetWindowPos(
            hwnd,
            None,
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            flags,
        );
        state.exact_video_resize.set(false);
        result?;
    }
    Ok(())
}

impl Viewer {
    /// Fits a desktop mapping to the launcher's local monitor without activating
    /// the window. The caller separately grants focus to the presented frame.
    pub fn enter_desktop_fullscreen(&self, anchor: isize) -> Result<()> {
        ensure!(
            self.state.mapped_only.get()
                && !matches!(self.state.desktop.get(), DesktopMode::Inactive),
            "fullscreen requires a desktop mapping"
        );
        let _scope = self.state.enter();
        let anchor = HWND(anchor as *mut _);
        // SAFETY: the launcher is borrowed only for this read. A stale HWND
        // must not silently redirect a fullscreen request to the primary display.
        let monitor = unsafe {
            ensure!(
                IsWindow(Some(anchor)).as_bool(),
                "launcher window is no longer available"
            );
            MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST)
        };
        let previous = self.state.desktop.get();
        let decorations = match previous {
            DesktopMode::Fullscreen { decorations, .. } => decorations,
            _ => style(self.hwnd) & DECORATIONS,
        };
        let changed = !previous.is_fullscreen();
        if changed {
            set_decorations(self.hwnd, WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX)?;
        }
        self.state.desktop.set(DesktopMode::Fullscreen {
            monitor,
            decorations,
        });
        if let Err(error) = refit(self.hwnd, changed) {
            self.state.desktop.set(previous);
            if changed {
                let _ = set_decorations(self.hwnd, decorations);
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn leave_desktop_for_app(&self) -> Result<()> {
        let previous = self.state.desktop.get();
        let DesktopMode::Fullscreen { decorations, .. } = previous else {
            self.state.desktop.set(DesktopMode::Inactive);
            return Ok(());
        };
        set_decorations(self.hwnd, decorations)?;
        self.state.desktop.set(DesktopMode::Inactive);
        // SAFETY: recompute the old nonclient area on this root. The APP
        // configuration immediately follows with its own client extent.
        if let Err(error) = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
            )
        } {
            self.state.desktop.set(previous);
            let _ = set_decorations(self.hwnd, WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX);
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn check_on_private_desktop() {
    use crate::test_support;
    fn bounds(hwnd: HWND) -> RECT {
        let mut rect = RECT::default();
        // SAFETY: only read HWNDs created by this isolated test thread.
        unsafe { GetWindowRect(hwnd, &mut rect).unwrap() };
        rect
    }
    let app = Viewer::new(true, true).unwrap();
    app.configure_mapping(9, &test_support::window(true, 1))
        .unwrap();
    let anchor = app.hwnd.0 as isize;
    let app_rect = bounds(app.hwnd);
    let app_style = style(app.hwnd);
    let desktop = Viewer::new(true, true).unwrap();
    let screen = monitor_info(app.hwnd).unwrap().rcMonitor;
    let size = [
        screen.left.abs_diff(screen.right),
        screen.top.abs_diff(screen.bottom),
    ];
    let info = DisplayInfo {
        display_id: 41,
        name: "source display".into(),
        revision: 3,
        bounds: [0, 0, size[0] as i32, size[1] as i32],
        dpi: 96,
        primary: true,
    };
    desktop.configure_desktop(&info).unwrap();
    assert!(app.enter_desktop_fullscreen(anchor).is_err());
    assert!(desktop.enter_desktop_fullscreen(0).is_err());
    let mut header = test_support::header(1, 1);
    header.size = size;
    header.mapping = anyremote_session::media::ViewMapping::Desktop {
        display_id: info.display_id,
        revision: info.revision,
        bounds: info.bounds,
        dpi: info.dpi,
    };
    desktop
        .set_picture(&header, desktop.source_crop(&header), None)
        .unwrap();
    let verify = || {
        assert_eq!(bounds(desktop.hwnd), screen);
        assert_eq!(client_extent(desktop.hwnd).unwrap(), size);
        assert_eq!(bounds(desktop.surface), screen);
        assert_eq!(desktop.size().unwrap(), size);
        let s = style(desktop.hwnd);
        assert!(s.contains(WS_POPUP));
        assert_eq!(s.0 & (WS_CAPTION | WS_THICKFRAME).0, 0);
        // SAFETY: read styles of only the isolated desktop fixture.
        let ex_style = unsafe { GetWindowLongW(desktop.hwnd, GWL_EXSTYLE) } as u32;
        assert_eq!(ex_style & WS_EX_TOPMOST.0, 0);
        assert_eq!(bounds(app.hwnd), app_rect);
        assert_eq!(style(app.hwnd), app_style);
    };
    desktop.enter_desktop_fullscreen(anchor).unwrap();
    desktop.enter_desktop_fullscreen(anchor).unwrap();
    verify();
    // SAFETY: all test windows live on a private desktop that is never
    // switched to. No changes to the host display topology or DPI are needed.
    unsafe {
        SendMessageW(
            desktop.hwnd,
            WM_DPICHANGED,
            Some(WPARAM(144 | (144 << 16))),
            Some(LPARAM((&app_rect as *const RECT) as isize)),
        );
        verify();
        desktop.state.exact_video_resize.set(true);
        SetWindowPos(
            desktop.hwnd,
            None,
            app_rect.left,
            app_rect.top,
            250,
            175,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .unwrap();
        desktop.state.exact_video_resize.set(false);
        SendMessageW(desktop.hwnd, WM_DISPLAYCHANGE, None, None);
        verify();
        let _ = ShowWindow(desktop.hwnd, SW_SHOWMINNOACTIVE);
        assert!(IsIconic(desktop.hwnd).as_bool());
        desktop.enter_desktop_fullscreen(anchor).unwrap();
        assert!(IsIconic(desktop.hwnd).as_bool());
        let _ = ShowWindow(desktop.hwnd, SW_RESTORE);
        verify();
        let DesktopMode::Fullscreen { decorations, .. } = desktop.state.desktop.get() else {
            unreachable!();
        };
        desktop.state.desktop.set(DesktopMode::Fullscreen {
            monitor: HMONITOR::default(),
            decorations,
        });
        SendMessageW(desktop.hwnd, WM_DISPLAYCHANGE, None, None);
        assert!(
            matches!(desktop.state.desktop.get(), DesktopMode::Fullscreen {monitor,..} if !monitor.is_invalid())
        );
        verify();
    }
    header.size = [200, 300];
    desktop
        .set_picture(&header, desktop.source_crop(&header), None)
        .unwrap();
    assert_eq!(desktop.size().unwrap(), viewport::fit(header.size, size));
    desktop
        .configure_mapping(12, &test_support::window(true, 1))
        .unwrap();
    assert!(!style(desktop.hwnd).contains(WS_POPUP));
    assert!(desktop.enter_desktop_fullscreen(anchor).is_err());
}
