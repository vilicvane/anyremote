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

/// Saved windowed/maximized state while a mapped remote APP is in borderless
/// monitor fullscreen (`window.fullscreen == true`), so exiting fullscreen
/// restores the original frame decorations, bounds, and maximized state cleanly.
#[derive(Clone, Copy, Debug)]
pub(super) struct AppFullscreen {
    pub(super) monitor: HMONITOR,
    pub(super) decorations: WINDOW_STYLE,
    pub(super) was_maximized: bool,
    pub(super) saved_rect: RECT,
}

const DECORATIONS: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_OVERLAPPEDWINDOW.0);

/// Best-effort hint to Windows Explorer's taskbar manager (`ITaskbarList2`) so
/// the local taskbar reliably lowers behind borderless fullscreen windows even
/// when fullscreen was entered before foreground activation or after a style
/// transition. Failures (e.g. headless/private test desktops without Explorer)
/// are silently ignored.
pub(super) fn mark_taskbar_fullscreen(hwnd: HWND, fullscreen: bool) {
    use windows::Win32::{
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::Shell::{ITaskbarList2, TaskbarList},
    };
    // SAFETY: called on the viewer STA GUI thread for our own live top-level
    // HWND; COM errors on non-interactive/test desktops are ignored.
    unsafe {
        if let Ok(list) =
            CoCreateInstance::<_, ITaskbarList2>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && list.HrInit().is_ok()
        {
            let _ = list.MarkFullscreenWindow(hwnd, fullscreen);
        }
    }
}

/// Re-asserts full-monitor geometry, `HWND_TOP` z-order, and Shell's fullscreen
/// taskbar mark whenever a fullscreen viewer becomes active.
pub(super) fn assert_active_fullscreen(hwnd: HWND) {
    let state = current();
    let is_desktop = state.desktop.get().is_fullscreen();
    let is_app = state.is_app_fullscreen();
    if !is_desktop && !is_app {
        return;
    }
    // SAFETY: queries only this thread's own live top-level HWND.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return;
        }
    }
    if is_desktop {
        let _ = refit(hwnd, false);
    } else {
        let _ = refit_app_fullscreen(hwnd, false);
    }
    // SAFETY: raises our active fullscreen window to top of non-topmost z-order
    // so Explorer immediately lowers the taskbar behind it.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    mark_taskbar_fullscreen(hwnd, true);
}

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

pub(super) fn refit_app_fullscreen(hwnd: HWND, frame_changed: bool) -> Result<()> {
    let state = current();
    let Some(saved) = state.app_fullscreen.get() else {
        return Ok(());
    };
    if state.exact_video_resize.get() {
        return Ok(());
    }
    let screen = match monitor_details(saved.monitor) {
        Ok(info) => info.rcMonitor,
        Err(_) => {
            // SAFETY: rebind to nearest remaining display if the original unplugged.
            let nearest = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let info = monitor_details(nearest)?;
            state.app_fullscreen.set(Some(AppFullscreen {
                monitor: nearest,
                ..saved
            }));
            info.rcMonitor
        }
    };
    let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
    if frame_changed {
        flags |= SWP_FRAMECHANGED;
    }
    // SAFETY: all geometry is in PMv2 screen pixels and belongs to this GUI thread.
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
        let insert_after = if frame_changed && GetForegroundWindow() == hwnd {
            flags &= !SWP_NOZORDER;
            Some(HWND_TOP)
        } else {
            None
        };
        let prev_resize = state.exact_video_resize.replace(true);
        let result = SetWindowPos(
            hwnd,
            insert_after,
            screen.left,
            screen.top,
            screen.right - screen.left,
            screen.bottom - screen.top,
            flags,
        );
        state.exact_video_resize.set(prev_resize);
        result?;
    }
    Ok(())
}

impl Viewer {
    pub(crate) fn is_app_fullscreen(&self) -> bool {
        self.state.is_app_fullscreen()
    }

    /// Synchronizes local borderless monitor fullscreen (`WS_POPUP` spanning
    /// `rcMonitor`, letting Windows Shell hide the local taskbar) with the
    /// remote mapped window's `fullscreen` state. Returns `true` on transition.
    pub(crate) fn sync_app_fullscreen(&self, window: &WindowInfo) -> Result<bool> {
        if !self.state.mapped_only.get()
            || !matches!(self.state.desktop.get(), DesktopMode::Inactive)
            || self.state.transient_popup.get()
            || self.state.floating_overlay.get()
        {
            return Ok(false);
        }
        let currently_fs = self.state.is_app_fullscreen();
        if window.fullscreen == currently_fs {
            return Ok(false);
        }
        let _scope = self.state.enter();
        if window.fullscreen {
            // SAFETY: read-only monitor, placement, and style queries on this GUI thread's HWND.
            let (monitor, was_maximized, saved_rect) = unsafe {
                let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let info = monitor_details(monitor)?;
                let was_maximized = IsZoomed(self.hwnd).as_bool();
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let saved_rect = if !was_maximized {
                    // For normal and snapped windows (Windows Snap / FancyZones),
                    // GetWindowRect captures the live snapped bounds rather than
                    // GetWindowPlacement's stale pre-snap floating rect.
                    let mut r = RECT::default();
                    GetWindowRect(self.hwnd, &mut r)?;
                    r
                } else if GetWindowPlacement(self.hwnd, &mut placement).is_ok() {
                    let r = placement.rcNormalPosition;
                    let dx = info.rcWork.left - info.rcMonitor.left;
                    let dy = info.rcWork.top - info.rcMonitor.top;
                    RECT {
                        left: r.left + dx,
                        top: r.top + dy,
                        right: r.right + dx,
                        bottom: r.bottom + dy,
                    }
                } else {
                    let mut r = RECT::default();
                    GetWindowRect(self.hwnd, &mut r)?;
                    r
                };
                (monitor, was_maximized, saved_rect)
            };
            let decorations = style(self.hwnd) & DECORATIONS;
            let prev_mode = self.state.applying_mode.replace(true);
            let prev_resize = self.state.exact_video_resize.replace(true);
            if was_maximized {
                // Clear WS_MAXIMIZE without stealing activation, prematurely
                // revealing a hidden window, or emitting a spurious
                // WindowMode::Normal intent back to the host.
                // SAFETY: read-only visibility query on this thread's own HWND.
                if unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
                    self.show_without_mode_intent(SW_SHOWNOACTIVATE);
                } else {
                    // SAFETY: clears WS_MAXIMIZE in-place on this hidden HWND.
                    unsafe {
                        let s = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
                        SetWindowLongW(self.hwnd, GWL_STYLE, (s & !WS_MAXIMIZE.0) as i32);
                    }
                    self.state.window_mode.set(Some(WindowMode::Normal));
                }
            }
            let set_res = set_decorations(self.hwnd, WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX);
            self.state.exact_video_resize.set(prev_resize);
            self.state.applying_mode.set(prev_mode);
            set_res?;
            self.state.app_fullscreen.set(Some(AppFullscreen {
                monitor,
                decorations,
                was_maximized,
                saved_rect,
            }));
            if let Err(error) = refit_app_fullscreen(self.hwnd, true) {
                self.state.app_fullscreen.set(None);
                let _ = set_decorations(self.hwnd, decorations);
                return Err(error);
            }
            mark_taskbar_fullscreen(self.hwnd, true);
            layout_picture(self.hwnd);
            if let Some(mut view) = self.state.mapped_view.get()
                && let Ok(size) = client_extent(self.hwnd)
                && !size.contains(&0)
            {
                view.last_viewport = Some(LocalViewport {
                    size,
                    dpi: view.dpi,
                });
                self.state.mapped_view.set(Some(view));
            }
            Ok(true)
        } else {
            self.leave_app_fullscreen(window.frame)?;
            Ok(true)
        }
    }

    pub(super) fn leave_app_fullscreen(
        &self,
        restore_frame: Option<anyremote_session::WindowFrame>,
    ) -> Result<()> {
        let Some(saved) = self.state.app_fullscreen.take() else {
            return Ok(());
        };
        let _scope = self.state.enter();
        let target_frame = restore_frame
            .or_else(|| self.state.frame.get())
            .unwrap_or(frame::STANDARD);
        let restored_style = frame::style_for(saved.decorations, target_frame);
        let prev_mode = self.state.applying_mode.replace(true);
        let prev_resize = self.state.exact_video_resize.replace(true);
        let result = (|| -> Result<()> {
            set_decorations(self.hwnd, restored_style)?;
            let w = (saved.saved_rect.right - saved.saved_rect.left).max(1);
            let h = (saved.saved_rect.bottom - saved.saved_rect.top).max(1);
            // SAFETY: restores this thread's own HWND to its pre-fullscreen bounds.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    saved.saved_rect.left,
                    saved.saved_rect.top,
                    w,
                    h,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
                if saved.was_maximized && !IsIconic(self.hwnd).as_bool() {
                    let show = if GetForegroundWindow() == self.hwnd {
                        SW_SHOWMAXIMIZED
                    } else {
                        SW_SHOWNOACTIVATE
                    };
                    self.show_without_mode_intent(show);
                }
            }
            Ok(())
        })();
        self.state.exact_video_resize.set(prev_resize);
        self.state.applying_mode.set(prev_mode);
        mark_taskbar_fullscreen(self.hwnd, false);
        result?;
        layout_picture(self.hwnd);
        viewport_changed(self.hwnd);
        Ok(())
    }

    /// Fits a desktop mapping to the launcher's local monitor (or the pointer's
    /// monitor when `anchor` is `None`, such as a taskbar Jump List launch)
    /// without activating the window. The caller separately grants focus to the
    /// presented frame.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn enter_desktop_fullscreen(&self, anchor: Option<isize>) -> Result<()> {
        self.enter_desktop_fullscreen_on(anchor, None).map(|_| ())
    }

    pub fn enter_desktop_fullscreen_on(
        &self,
        anchor: Option<isize>,
        preferred_monitor: Option<[i32; 4]>,
    ) -> Result<[i32; 4]> {
        ensure!(
            self.state.mapped_only.get()
                && !matches!(self.state.desktop.get(), DesktopMode::Inactive),
            "fullscreen requires a desktop mapping"
        );
        let _scope = self.state.enter();
        // SAFETY: when a launcher anchor HWND is provided, read its monitor and
        // reject a stale/null handle rather than silently jumping to the primary
        // display. When invoked from a Jump List or shell action (`None`),
        // prefer the remembered local monitor if still attached, otherwise
        // resolve the monitor under the current pointer (falling back to primary).
        let monitor = unsafe {
            match anchor {
                None => {
                    let remembered = preferred_monitor.and_then(|[l, t, r, b]| {
                        let rect = RECT {
                            left: l,
                            top: t,
                            right: r,
                            bottom: b,
                        };
                        let candidate = MonitorFromRect(&rect, MONITOR_DEFAULTTONULL);
                        if candidate.is_invalid() {
                            return None;
                        }
                        let info = monitor_details(candidate).ok()?;
                        (info.rcMonitor.left == l
                            && info.rcMonitor.top == t
                            && info.rcMonitor.right == r
                            && info.rcMonitor.bottom == b)
                            .then_some(candidate)
                    });
                    if let Some(monitor) = remembered {
                        monitor
                    } else {
                        let mut cursor = POINT::default();
                        if GetCursorPos(&mut cursor).is_ok() {
                            MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
                        } else {
                            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
                        }
                    }
                }
                Some(raw) => {
                    let anchor = HWND(raw as *mut _);
                    ensure!(
                        IsWindow(Some(anchor)).as_bool(),
                        "launcher window is no longer available"
                    );
                    MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST)
                }
            }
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
        mark_taskbar_fullscreen(self.hwnd, true);
        let info = monitor_details(monitor)?;
        Ok([
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ])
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
        mark_taskbar_fullscreen(self.hwnd, false);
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
    assert!(app.enter_desktop_fullscreen(Some(anchor)).is_err());
    assert!(desktop.enter_desktop_fullscreen(Some(0)).is_err());
    // Shell/Jump List entry (`None`) resolves the pointer/primary monitor cleanly.
    desktop.enter_desktop_fullscreen(None).unwrap();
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
    desktop.enter_desktop_fullscreen(Some(anchor)).unwrap();
    desktop.enter_desktop_fullscreen(Some(anchor)).unwrap();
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
        desktop.enter_desktop_fullscreen(Some(anchor)).unwrap();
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
    assert!(desktop.enter_desktop_fullscreen(Some(anchor)).is_err());

    // Remote mapped APP borderless fullscreen covers rcMonitor (over taskbar)
    // and restores exact saved bounds and frame decorations upon exit.
    let mut app_win = test_support::window(true, 2);
    app_win.fullscreen = true;
    assert!(app.sync_app_fullscreen(&app_win).unwrap());
    assert!(app.is_app_fullscreen());
    assert_eq!(bounds(app.hwnd), screen);
    assert_eq!(client_extent(app.hwnd).unwrap(), size);
    assert!(style(app.hwnd).contains(WS_POPUP));
    assert_eq!(style(app.hwnd).0 & (WS_CAPTION | WS_THICKFRAME).0, 0);
    // Repeated fullscreen sync is an idempotent no-op.
    assert!(!app.sync_app_fullscreen(&app_win).unwrap());
    // DPI / display notifications preserve full monitor coverage.
    // SAFETY: sends synthetic WM_DPICHANGED to this test thread's isolated private-desktop HWND.
    unsafe {
        SendMessageW(
            app.hwnd,
            WM_DPICHANGED,
            Some(WPARAM(144 | (144 << 16))),
            Some(LPARAM((&app_rect as *const RECT) as isize)),
        );
        assert_eq!(bounds(app.hwnd), screen);
    }
    app_win.fullscreen = false;
    assert!(app.sync_app_fullscreen(&app_win).unwrap());
    assert!(!app.is_app_fullscreen());
    assert!(!style(app.hwnd).contains(WS_POPUP));
    assert_eq!(bounds(app.hwnd), app_rect);

    // Entering app fullscreen on a still-hidden pre-maximized viewer clears
    // WS_MAXIMIZE in-place without prematurely revealing the window.
    let hidden_max = Viewer::new(false, true).unwrap();
    let mut hidden_win = test_support::window(false, 3);
    hidden_win.mode = Some(WindowMode::Maximized);
    hidden_max.configure_mapping(14, &hidden_win).unwrap();
    hidden_win.fullscreen = true;
    // SAFETY: queries only our own private-desktop test HWND.
    unsafe {
        assert!(!IsWindowVisible(hidden_max.hwnd).as_bool());
        assert!(IsZoomed(hidden_max.hwnd).as_bool());
        assert!(hidden_max.sync_app_fullscreen(&hidden_win).unwrap());
        assert!(hidden_max.is_app_fullscreen());
        assert!(!IsWindowVisible(hidden_max.hwnd).as_bool());
        assert!(!IsZoomed(hidden_max.hwnd).as_bool());
        assert_eq!(bounds(hidden_max.hwnd), screen);
    }
}
