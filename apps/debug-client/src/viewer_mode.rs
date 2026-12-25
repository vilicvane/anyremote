//! Distinguish native user changes from the changes we make to reflect the source.
use super::*;

pub(super) fn restore_position(
    mut position: crate::desktop_resume::WindowPosition,
) -> Option<crate::desktop_resume::WindowPosition> {
    let [left, top, right, bottom] = position.bounds;
    let width = right.checked_sub(left).filter(|w| *w > 0)?;
    let height = bottom.checked_sub(top).filter(|h| *h > 0)?;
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
    let screen = monitor.rcMonitor;
    if left < screen.right && right > screen.left && top < screen.bottom && bottom > screen.top {
        return Some(position);
    }
    // A monitor can disappear while the source desktop is suspended. Keep
    // the frame and restore-to-maximized state, with reachable normal bounds.
    let work = monitor.rcWork;
    let available_width = work.right.checked_sub(work.left).filter(|w| *w > 0)?;
    let available_height = work.bottom.checked_sub(work.top).filter(|h| *h > 0)?;
    let width = width.min(available_width);
    let height = height.min(available_height);
    let left = work.left + (available_width - width) / 2;
    let top = work.top + (available_height - height) / 2;
    position.bounds = [left, top, left + width, top + height];
    Some(position)
}

fn read(hwnd: HWND) -> WindowMode {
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
        // SAFETY: ShowWindow can synchronously deliver WM_SIZE on this same thread.
        let _ = unsafe { ShowWindow(self.hwnd, command) };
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
            return true;
        }
        // SAFETY: only read visibility and foreground identity of our own top level.
        if self.state.modal_depth.get() != 0 || !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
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
        read(self.hwnd) == mode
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

    pub(crate) fn viewport_before_maximize(
        &self,
        attachment: u64,
        source: &WindowInfo,
    ) -> Option<LocalViewport> {
        self.local_viewport(attachment).or_else(|| {
            // A restored source can already be maximized while the local HWND
            // is still iconic. Use its actual source extent at the mapped DPI.
            let view = self
                .state
                .mapped_view
                .get()
                .filter(|v| v.attachment == attachment)?;
            Some(LocalViewport {
                size: viewport::local_client_extent(source, view.dpi),
                dpi: view.dpi,
            })
        })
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
