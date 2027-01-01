//! Distinguish native user changes from the changes we make to reflect the source.
use super::*;

pub(super) fn clamp_restored_bounds(bounds: [i32; 4], work: [i32; 4]) -> Option<[i32; 4]> {
    const SNAP_OVERHANG: i32 = 32;
    let [left, top, right, bottom] = bounds;
    let [w_left, w_top, w_right, w_bottom] = work;
    let width = right.checked_sub(left).filter(|w| *w > 0)?;
    let height = bottom.checked_sub(top).filter(|h| *h > 0)?;
    let avail_w = w_right.checked_sub(w_left).filter(|w| *w > 0)?;
    let avail_h = w_bottom.checked_sub(w_top).filter(|h| *h > 0)?;

    // Preserve snapped windows whose invisible DWM resize shadow extends slightly
    // past the left/right/bottom work-area edge while keeping the titlebar reachable.
    let fits_with_snap = width <= avail_w + SNAP_OVERHANG * 2
        && height <= avail_h + SNAP_OVERHANG
        && left >= w_left - SNAP_OVERHANG
        && right <= w_right + SNAP_OVERHANG
        && top >= w_top
        && bottom <= w_bottom + SNAP_OVERHANG;
    if fits_with_snap {
        return Some(bounds);
    }

    let clamped_w = width.min(avail_w);
    let clamped_h = height.min(avail_h);
    let intersects_horizontally = left < w_right && right > w_left;
    let intersects_vertically = top < w_bottom && bottom > w_top;
    let (new_left, new_top) = if intersects_horizontally && intersects_vertically {
        (
            left.clamp(w_left, (w_right - clamped_w).max(w_left)),
            top.clamp(w_top, (w_bottom - clamped_h).max(w_top)),
        )
    } else {
        (
            w_left + (avail_w - clamped_w) / 2,
            w_top + (avail_h - clamped_h) / 2,
        )
    };
    Some([new_left, new_top, new_left + clamped_w, new_top + clamped_h])
}

pub(super) fn restore_position(
    mut position: crate::desktop_resume::WindowPosition,
) -> Option<crate::desktop_resume::WindowPosition> {
    let [left, top, right, bottom] = position.bounds;
    right.checked_sub(left).filter(|w| *w > 0)?;
    bottom.checked_sub(top).filter(|h| *h > 0)?;
    let _dpi = state::Dpi::acquire().ok()?;
    let rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    // SAFETY: this is a read-only monitor lookup with a physical screen rectangle.
    let nearest = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
    let monitor = monitor_details(nearest).ok()?;
    let work = monitor.rcWork;
    position.bounds = clamp_restored_bounds(
        position.bounds,
        [work.left, work.top, work.right, work.bottom],
    )?;
    Some(position)
}

pub(super) fn read(hwnd: HWND) -> WindowMode {
    // SAFETY: query only the live PMv2 root on its owning thread.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            WindowMode::Minimized
        } else if IsZoomed(hwnd).as_bool() {
            WindowMode::Maximized
        } else {
            WindowMode::Normal
        }
    }
}

pub(super) fn observe(hwnd: HWND) {
    let state = current();
    let mode = read(hwnd);
    let previous = state.window_mode.replace(Some(mode));
    if let Some(previous) = previous
        && previous != mode
        && !state.applying_mode.get()
        && let Some(view) = state.mapped_view.get()
    {
        if mode != WindowMode::Minimized && state.is_resizable_layout_window() {
            state.skip_layout_persist.set(false);
        }
        frame::clear_click();
        enqueue(Event::WindowMode {
            attachment: view.attachment,
            previous,
            current: mode,
        });
    } else if previous.is_some_and(|prev| prev != mode) {
        frame::clear_click();
    }
}

fn should_skip_maximized_open_transition(
    was_visible: bool,
    was_zoomed: bool,
    hidden_caption: bool,
    command: SHOW_WINDOW_CMD,
) -> bool {
    let revealing = !matches!(
        command,
        SW_HIDE | SW_MINIMIZE | SW_SHOWMINIMIZED | SW_SHOWMINNOACTIVE | SW_FORCEMINIMIZE
    );
    revealing && !was_visible && hidden_caption && (was_zoomed || command == SW_SHOWMAXIMIZED)
}

impl Viewer {
    /// Measure the viewport User32 will show without changing the visible HWND.
    /// After the transition we still read the actual size (work area, DPI or
    /// decoration may have changed during the round trip).
    pub(crate) fn viewport_for_mode(&self, mode: WindowMode) -> Option<LocalViewport> {
        let _scope = self.state.enter();
        let current = read(self.hwnd);
        // SAFETY: all queries concern our own PMv2 top-level window.
        unsafe {
            if mode == current
                || current == WindowMode::Minimized
                || self.state.modal_depth.get() != 0
                || !IsWindowVisible(self.hwnd).as_bool()
            {
                return None;
            }
            let dpi = GetDpiForWindow(self.hwnd);
            let mut border = RECT::default();
            frame::outer_rect(self.hwnd, &mut border, dpi).ok()?;
            let (width, height) = match mode {
                WindowMode::Normal => {
                    let mut placement = WINDOWPLACEMENT {
                        length: size_of::<WINDOWPLACEMENT>() as u32,
                        ..Default::default()
                    };
                    GetWindowPlacement(self.hwnd, &mut placement).ok()?;
                    let r = placement.rcNormalPosition;
                    (
                        r.right - r.left - (border.right - border.left),
                        r.bottom - r.top - (border.bottom - border.top),
                    )
                }
                WindowMode::Maximized if GetForegroundWindow() == self.hwnd => {
                    let work = work_area(self.hwnd).ok()?;
                    // The sizing frame extends beyond the monitor work area.
                    // Only the system caption still occupies space inside it.
                    let caption = if frame::hidden_caption() {
                        0
                    } else {
                        border.left - border.top
                    };
                    (work.right - work.left, work.bottom - work.top - caption)
                }
                _ => return None,
            };
            (width > 0 && height > 0 && dpi != 0).then_some(LocalViewport {
                size: [width as u32, height as u32],
                dpi,
            })
        }
    }

    pub(super) fn show_without_mode_intent(&self, command: SHOW_WINDOW_CMD) {
        let previous = self.state.applying_mode.replace(true);
        // Windows 11 DWM's open animation on a hidden maximized window whose
        // `WM_NCCALCSIZE` removes the system caption overshoots past the top
        // monitor edge by the frame overhang before snapping back at animation
        // end. Suppress only that initial hidden->visible transition and
        // restore DWM transitions immediately after the first composed frame so
        // later minimize/restore/unmaximize actions keep native animations.
        let skip_transition = should_skip_maximized_open_transition(
            // SAFETY: read-only visibility query on this thread's live HWND.
            unsafe { IsWindowVisible(self.hwnd).as_bool() },
            // SAFETY: read-only zoom state query on this thread's live HWND.
            unsafe { IsZoomed(self.hwnd).as_bool() },
            self.has_hidden_caption(),
            command,
        );
        if skip_transition {
            let disable = windows::core::BOOL(1);
            // SAFETY: temporarily disables DWM transitions on this owned HWND.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&raw const disable).cast(),
                    size_of::<windows::core::BOOL>() as u32,
                );
            }
        }
        // SAFETY: ShowWindow can synchronously deliver WM_SIZE on this same thread.
        let _ = unsafe { ShowWindow(self.hwnd, command) };
        if skip_transition {
            // Wait for DWM to latch the initial visible frame before clearing
            // the attribute so DWM cannot observe `0` early and still play the
            // buggy open zoom. Returns immediately when composition is off.
            // SAFETY: DwmFlush takes no pointers.
            let _ = unsafe { DwmFlush() };
            let enable = windows::core::BOOL(0);
            // SAFETY: re-enables default DWM transitions on this owned HWND.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&raw const enable).cast(),
                    size_of::<windows::core::BOOL>() as u32,
                );
            }
        }
        self.state.window_mode.set(Some(read(self.hwnd)));
        self.state.applying_mode.set(previous);
    }

    /// A false result defers until the user's move loop finishes or this HWND
    /// is foreground. Windows has no SW_SHOWMAXIMIZED-without-activation flag.
    pub(crate) fn reflect_mode(&self, mode: WindowMode) -> bool {
        if self.state.is_app_fullscreen() && mode != WindowMode::Minimized {
            return true;
        }
        if read(self.hwnd) == mode {
            if mode == WindowMode::Maximized && self.state.is_resizable_layout_window() {
                self.state.skip_layout_persist.set(false);
            }
            return true;
        }
        if self.state.modal_depth.get() != 0 {
            return false;
        }
        // SAFETY: only read visibility and foreground identity of our own top level.
        if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            // A still-hidden pre-maximized HWND asked to reflect `Normal` must
            // clear `WS_MAXIMIZE` in place without calling `ShowWindow` (which
            // would prematurely show the HWND) so initial viewport negotiation
            // can never deadlock waiting for visibility.
            if mode == WindowMode::Normal && read(self.hwnd) == WindowMode::Maximized {
                let prev_mode = self.state.applying_mode.replace(true);
                let prev_resize = self.state.exact_video_resize.replace(true);
                // SAFETY: updates style of this GUI thread's hidden top-level HWND.
                unsafe {
                    let style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
                    SetWindowLongW(self.hwnd, GWL_STYLE, (style & !WS_MAXIMIZE.0) as i32);
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
                self.state.window_mode.set(Some(read(self.hwnd)));
                self.state.exact_video_resize.set(prev_resize);
                self.state.applying_mode.set(prev_mode);
                return read(self.hwnd) == WindowMode::Normal;
            }
            return false;
        }
        let command = match mode {
            WindowMode::Minimized => SW_SHOWMINNOACTIVE,
            WindowMode::Normal => SW_SHOWNOACTIVATE,
            // SAFETY: read User32's foreground identity immediately before
            // calling a show command that can activate this HWND.
            WindowMode::Maximized if unsafe { GetForegroundWindow() } == self.hwnd => {
                SW_SHOWMAXIMIZED
            }
            WindowMode::Maximized => return false,
        };
        let previous = self.state.exact_video_resize.replace(true);
        self.show_without_mode_intent(command);
        // Restoring an iconic window whose last state was maximized first
        // returns to that state. ShowNormal explicitly requests restored bounds.
        if mode == WindowMode::Normal && read(self.hwnd) == WindowMode::Maximized {
            self.show_without_mode_intent(SW_SHOWNOACTIVATE);
        }
        self.state.exact_video_resize.set(previous);
        let matched = read(self.hwnd) == mode;
        if matched && mode == WindowMode::Maximized && self.state.is_resizable_layout_window() {
            self.state.skip_layout_persist.set(false);
        }
        matched
    }

    pub(crate) fn viewport_after_mode(&self, attachment: u64) -> Option<LocalViewport> {
        let viewport = self.local_viewport(attachment)?;
        let mut view = self.state.mapped_view.get()?;
        // reflect_mode suppressed the intermediate WM_SIZE from restoring a
        // minimized maximized window. Bind the next ACK to the final size.
        view.last_viewport = Some(viewport);
        self.state.mapped_view.set(Some(view));
        Some(viewport)
    }

    pub(crate) fn natural_source_viewport(
        &self,
        attachment: u64,
        source: &WindowInfo,
    ) -> Option<LocalViewport> {
        let view = self
            .state
            .mapped_view
            .get()
            .filter(|v| v.attachment == attachment)?;
        Some(LocalViewport {
            size: viewport::local_client_extent(source, view.dpi),
            dpi: view.dpi,
        })
    }

    pub(crate) fn viewport_before_maximize(
        &self,
        attachment: u64,
        source: &WindowInfo,
    ) -> Option<LocalViewport> {
        self.local_viewport(attachment)
            .or_else(|| self.natural_source_viewport(attachment, source))
    }

    pub(crate) fn restore_minimized_background(&self, source_minimized: bool) -> bool {
        if source_minimized || self.state.resume_minimized.get() {
            self.state.resume_minimized.set(false);
            self.show_without_mode_intent(SW_SHOWMINNOACTIVE);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod restore_bounds_tests {
    use super::{clamp_restored_bounds, should_skip_maximized_open_transition};
    use windows::Win32::UI::WindowsAndMessaging::{
        SW_HIDE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNA,
    };

    #[test]
    fn skips_dwm_open_transition_only_for_hidden_maximized_custom_caption_reveals() {
        // Hidden pre-maximized custom-caption window revealed via SW_SHOWNA or SW_SHOWMAXIMIZED.
        assert!(should_skip_maximized_open_transition(
            false, true, true, SW_SHOWNA
        ));
        assert!(should_skip_maximized_open_transition(
            false,
            true,
            true,
            SW_SHOWMAXIMIZED
        ));
        assert!(should_skip_maximized_open_transition(
            false, true, true, SW_SHOW
        ));
        assert!(should_skip_maximized_open_transition(
            false,
            false,
            true,
            SW_SHOWMAXIMIZED
        ));
        // Standard system-caption windows keep native DWM open animation.
        assert!(!should_skip_maximized_open_transition(
            false, true, false, SW_SHOWNA
        ));
        // Normal (non-maximized) windows keep native DWM open animation.
        assert!(!should_skip_maximized_open_transition(
            false, false, true, SW_SHOWNA
        ));
        // Already-visible transitions (minimize/restore/maximize) keep native animations.
        assert!(!should_skip_maximized_open_transition(
            true,
            true,
            true,
            SW_SHOWMAXIMIZED
        ));
        assert!(!should_skip_maximized_open_transition(
            true, false, true, SW_RESTORE
        ));
        // Hiding or minimizing a hidden window never suppresses transitions.
        assert!(!should_skip_maximized_open_transition(
            false,
            true,
            true,
            SW_SHOWMINNOACTIVE
        ));
        assert!(!should_skip_maximized_open_transition(
            false,
            true,
            true,
            SW_MINIMIZE
        ));
        assert!(!should_skip_maximized_open_transition(
            false, true, true, SW_HIDE
        ));
    }

    #[test]
    fn preserves_normal_and_snapped_bounds_within_work_area() {
        let work = [0, 0, 2880, 1824];
        assert_eq!(
            clamp_restored_bounds([200, 150, 1400, 1050], work),
            Some([200, 150, 1400, 1050])
        );
        // Windows 11 left-half snapped window has invisible 14px DWM border overhang.
        assert_eq!(
            clamp_restored_bounds([-14, 0, 1454, 1838], work),
            Some([-14, 0, 1454, 1838])
        );
    }

    #[test]
    fn clamps_partially_offscreen_and_centers_completely_offscreen_bounds() {
        let work = [0, 0, 1920, 1040];
        // Oversized window from a 4K display clamps to current work area.
        assert_eq!(
            clamp_restored_bounds([100, -50, 2500, 1600], work),
            Some([0, 0, 1920, 1040])
        );
        // Window from an unplugged secondary monitor centers cleanly on fallback monitor.
        assert_eq!(
            clamp_restored_bounds([3000, 200, 4000, 800], work),
            Some([460, 220, 1460, 820])
        );
    }
}
