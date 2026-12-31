//! Native decoration for a mapped APP. The remote client rectangle is also
//! the local video rectangle, including custom title bars drawn by the APP.
use super::*;
use anyremote_session::WindowFrame;

pub(super) const STANDARD: WindowFrame = WindowFrame {
    system_caption: true,
    can_minimize: true,
    can_maximize: true,
    can_resize: true,
};

pub(super) fn style_for(style: WINDOW_STYLE, frame: WindowFrame) -> WINDOW_STYLE {
    let mut next = style & !(WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_THICKFRAME);
    if frame.can_minimize {
        next |= WS_MINIMIZEBOX;
    }
    if frame.can_maximize {
        next |= WS_MAXIMIZEBOX;
    }
    if frame.can_resize {
        next |= WS_THICKFRAME;
    }
    next
}

impl Viewer {
    pub(crate) fn fixed_source_size(&self) -> bool {
        self.state
            .frame
            .get()
            .is_some_and(|frame| !frame.can_resize)
    }

    pub(crate) fn sync_source_frame(&self, window: &WindowInfo) -> Result<()> {
        let _ = self.sync_app_fullscreen(window)?;
        if self.state.is_app_fullscreen()
            || self.state.floating_frameless.get()
            || self.state.transient_popup.get()
        {
            if let Some(frame) = window.frame {
                self.state.frame.set(Some(frame));
            }
            return Ok(());
        }
        let Some(frame) = window.frame else {
            return Ok(());
        };
        self.update_frame(Some(frame))?;
        if window.minimized || !window.visible {
            return Ok(());
        }
        // SAFETY: the viewer owns the PMv2 root. Both extents are compared
        // in pixels of the local monitor, including system-scaled source apps.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let natural = viewport::local_client_extent(window, dpi);
        let previous = self.source_frame.replace(Some((frame, natural)));
        let Some(view) = self.state.mapped_view.get() else {
            return Ok(());
        };
        let Some(local) = self.local_viewport(view.attachment) else {
            return Ok(());
        };
        if previous == Some((frame, natural)) || local.size == natural {
            return Ok(());
        }
        if !frame.can_resize {
            // If a fixed-size window was pre-maximized from a saved app slot
            // before its real WindowFrame arrived, clear WS_MAXIMIZE while still
            // hidden (never SW_SHOWNOACTIVATE, which would show the HWND before
            // the first frame and bypass hidden recentering) so
            // `resize_native_client` can resize and center it cleanly.
            if self.state.restored_from_hint.get()
                // SAFETY: read-only visibility/mode queries on this GUI thread's HWND.
                && unsafe { !IsWindowVisible(self.hwnd).as_bool() && IsZoomed(self.hwnd).as_bool() }
            {
                let prev_exact = self.state.exact_video_resize.replace(true);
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
                self.state.exact_video_resize.set(prev_exact);
            }
            self.resize_native_client(view, local.size, natural, true)?;
        } else if previous.is_some_and(|(old, _)| old == frame) {
            // A running viewport request may already be settling. Only a
            // change of decoration reasserts the user's resizable viewport.
            return Ok(());
        }
        self.retry_viewport(view.attachment);
        Ok(())
    }

    pub(crate) fn handles_hit(&self, hit: WindowHit) -> bool {
        can_handle(hit, self.state.frame.get())
    }

    pub(crate) fn clear_native_frame_click(&self) {
        self.state.last_frame_click.set(None);
    }

    pub(crate) fn record_native_frame_click(
        &self,
        attachment: u64,
        hit: WindowHit,
        screen: [i32; 2],
        down_at: std::time::Instant,
    ) {
        let _scope = self.state.enter();
        record_click(self.hwnd, attachment, hit, screen, down_at);
    }

    pub(crate) fn consume_native_frame_double_click(
        &self,
        attachment: u64,
        hit: WindowHit,
        screen: [i32; 2],
        down_at: std::time::Instant,
    ) -> bool {
        let _scope = self.state.enter();
        let Some(previous) = self.state.last_frame_click.get() else {
            return false;
        };
        let Some((outer, zoomed)) = snapshot(self.hwnd) else {
            self.state.last_frame_click.set(None);
            return false;
        };
        let (max_time, max_delta) = double_click_limits(self.hwnd);
        if matches_double_click(
            previous, attachment, hit, screen, down_at, outer, zoomed, max_time, max_delta,
        ) {
            self.state.last_frame_click.set(None);
            true
        } else {
            false
        }
    }

    pub(crate) fn update_frame(&self, frame: Option<WindowFrame>) -> Result<()> {
        let _scope = self.state.enter();
        if self.state.transient_popup.get()
            || self.state.floating_frameless.get()
            || self.state.is_app_fullscreen()
        {
            if let Some(frame) = frame {
                self.state.frame.set(Some(frame));
            }
            return Ok(());
        }
        // A mapping HWND is bound to one source for its lifetime. Minimized
        // sources and an in-progress DPI change can temporarily have no hint.
        let Some(new) = frame else { return Ok(()) };
        let preserve_outer = self.state.preserve_outer_on_first_frame.replace(false);
        let old = self.state.frame.get().unwrap_or(STANDARD);
        if old == new {
            return Ok(());
        }
        let hwnd = self.hwnd;
        // SAFETY: this GUI thread owns the HWND. Preserve visibility, system
        // menu, taskbar identity, and every style unrelated to frame controls.
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let next = style_for(WINDOW_STYLE(style), new).0;
            let mut flags = SWP_NOACTIVATE | SWP_NOZORDER | SWP_FRAMECHANGED;
            let mut origin = POINT::default();
            let mut rect = RECT::default();
            if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() || preserve_outer {
                // Restored windows created from saved outer bounds while the
                // source's frame hint was still unknown (e.g. minimized or mid-
                // DPI transition) must keep their saved outer rectangle when
                // dropping the temporary placeholder system caption, rather
                // than shifting window.top down by the caption bar height.
                flags |= SWP_NOMOVE | SWP_NOSIZE;
            } else {
                GetClientRect(hwnd, &mut rect)?;
                ClientToScreen(hwnd, &mut origin).ok()?;
                adjust_rect(
                    hwnd,
                    &mut rect,
                    WINDOW_STYLE(next),
                    GetDpiForWindow(hwnd),
                    !new.system_caption,
                )?;
            }
            if style != next && SetWindowLongW(hwnd, GWL_STYLE, next as i32) == 0 {
                return Err(windows::core::Error::from_thread().into());
            }
            let previous = self.state.exact_video_resize.replace(true);
            let previous_frame = self.state.frame.replace(frame);
            let result = SetWindowPos(
                hwnd,
                None,
                origin.x + rect.left,
                origin.y + rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                flags,
            );
            if result.is_err() {
                self.state.frame.set(previous_frame);
                if style != next {
                    SetWindowLongW(hwnd, GWL_STYLE, style as i32);
                }
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.state.exact_video_resize.set(previous);
            result?;
        }
        // A changed maximized work area or a system size constraint may
        // legitimately alter the viewport. Dedup against the last submission.
        viewport_changed(hwnd);
        Ok(())
    }
}

pub(super) fn can_handle(hit: WindowHit, frame: Option<WindowFrame>) -> bool {
    native_hit(hit).is_some_and(|ht| ht == HTCAPTION || frame.is_none_or(|f| f.can_resize))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NativeFrameClick {
    pub attachment: u64,
    pub hit: WindowHit,
    pub screen: [i32; 2],
    pub down_at: std::time::Instant,
    pub outer: [i32; 4],
    pub zoomed: bool,
}

pub(super) fn supports_double_click(hit: WindowHit) -> bool {
    matches!(hit, WindowHit::Caption | WindowHit::Top | WindowHit::Bottom)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn matches_double_click(
    previous: NativeFrameClick,
    attachment: u64,
    hit: WindowHit,
    screen: [i32; 2],
    down_at: std::time::Instant,
    outer: [i32; 4],
    zoomed: bool,
    max_time: std::time::Duration,
    max_delta: [i32; 2],
) -> bool {
    supports_double_click(hit)
        && previous.attachment == attachment
        && previous.hit == hit
        && previous.outer == outer
        && previous.zoomed == zoomed
        && down_at.saturating_duration_since(previous.down_at) <= max_time
        && (screen[0] - previous.screen[0]).abs() <= max_delta[0]
        && (screen[1] - previous.screen[1]).abs() <= max_delta[1]
}

pub(super) fn snapshot(hwnd: HWND) -> Option<([i32; 4], bool)> {
    let mut rect = RECT::default();
    // SAFETY: read-only geometry and state queries on this thread's live root HWND.
    unsafe {
        if IsIconic(hwnd).as_bool() || GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        Some((
            [rect.left, rect.top, rect.right, rect.bottom],
            IsZoomed(hwnd).as_bool(),
        ))
    }
}

pub(super) fn double_click_limits(hwnd: HWND) -> (std::time::Duration, [i32; 2]) {
    // SAFETY: read-only OS double-click thresholds and this thread's window DPI.
    unsafe {
        let time_ms = u64::from(windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime())
            .clamp(100, 5000);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let min_slop = ((4 * u64::from(dpi)) / 96).max(4) as i32;
        let dx = (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(min_slop);
        let dy = (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(min_slop);
        (std::time::Duration::from_millis(time_ms), [dx, dy])
    }
}

pub(super) fn clear_click() {
    current().last_frame_click.set(None);
}

pub(super) fn record_click(
    hwnd: HWND,
    attachment: u64,
    hit: WindowHit,
    screen: [i32; 2],
    down_at: std::time::Instant,
) {
    let next = supports_double_click(hit)
        .then(|| snapshot(hwnd))
        .flatten()
        .map(|(outer, zoomed)| NativeFrameClick {
            attachment,
            hit,
            screen,
            down_at,
            outer,
            zoomed,
        });
    current().last_frame_click.set(next);
}

pub(super) fn hidden_caption() -> bool {
    current()
        .frame
        .get()
        .is_some_and(|frame| !frame.system_caption)
}

fn adjust_rect(
    hwnd: HWND,
    rect: &mut RECT,
    style: WINDOW_STYLE,
    dpi: u32,
    hidden: bool,
) -> Result<()> {
    let top = rect.top;
    // SAFETY: read the extended style on our GUI thread; rect is writable.
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
        AdjustWindowRectExForDpi(rect, style, false, ex, dpi)?;
    }
    if hidden {
        rect.top = top;
    }
    Ok(())
}

pub(super) fn outer_rect(hwnd: HWND, rect: &mut RECT, dpi: u32) -> Result<()> {
    // SAFETY: caller owns the active viewer HWND and has entered its scope.
    let style = WINDOW_STYLE(unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32);
    adjust_rect(hwnd, rect, style, dpi, hidden_caption())
}

/// Invisible DWM resize-border overhang `[left, top, right, bottom]` of a live
/// normal window, bounded by the corresponding non-client `frame` margins.
pub(super) fn invisible_insets(hwnd: HWND, frame: &RECT) -> [i32; 4] {
    use windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS;
    let mut win = RECT::default();
    let mut ext = RECT::default();
    // SAFETY: read-only geometry queries on the live GUI-thread HWND.
    let ok = unsafe {
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && !IsZoomed(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut win).is_ok()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut ext).cast(),
                size_of::<RECT>() as u32,
            )
            .is_ok()
    };
    if !ok {
        return [0, 0, 0, 0];
    }
    [
        (ext.left - win.left).clamp(0, (-frame.left).max(0)),
        (ext.top - win.top).clamp(0, (-frame.top).max(0)),
        (win.right - ext.right).clamp(0, frame.right.max(0)),
        (win.bottom - ext.bottom).clamp(0, frame.bottom.max(0)),
    ]
}

/// SAFETY: called only with the original arguments of WM_NCCALCSIZE.
pub(super) unsafe fn nonclient(hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: WM_NCCALCSIZE supplies writable storage that is valid until
    // this callback returns. No Rust reference aliases DefWindowProc's write.
    unsafe {
        // The proposed RECT is the first field for both documented forms.
        let rect = lp.0 as *mut RECT;
        let proposed = *rect;
        DefWindowProcW(hwnd, WM_NCCALCSIZE, wp, lp);
        let top_inset = if IsZoomed(hwnd).as_bool() {
            (*rect).left - proposed.left
        } else {
            0
        };
        (*rect).top = (proposed.top + top_inset).min((*rect).bottom);
    }
    LRESULT(0)
}

pub(super) fn hit_test(hwnd: HWND, screen: [i32; 2]) -> Option<LRESULT> {
    let mut p = POINT {
        x: screen[0],
        y: screen[1],
    };
    let mut r = RECT::default();
    // SAFETY: both queries use this live root HWND and thread-local PMv2 coordinates.
    unsafe {
        ScreenToClient(hwnd, &mut p).ok().ok()?;
        GetClientRect(hwnd, &mut r).ok()?;
        let top = p.y < 0;
        let bottom = p.y >= r.bottom;
        let left = p.x < 0;
        let right = p.x >= r.right;
        let hit = if !top && !bottom && !left && !right {
            HTCLIENT
        } else if IsZoomed(hwnd).as_bool()
            || GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_THICKFRAME.0 == 0
        {
            HTBORDER
        } else {
            let dpi = GetDpiForWindow(hwnd);
            let grip = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            if p.x < grip && p.y < grip {
                HTTOPLEFT
            } else if p.x >= r.right - grip && p.y < grip {
                HTTOPRIGHT
            } else if p.x < grip && p.y >= r.bottom - grip {
                HTBOTTOMLEFT
            } else if p.x >= r.right - grip && p.y >= r.bottom - grip {
                HTBOTTOMRIGHT
            } else if top {
                HTTOP
            } else if bottom {
                HTBOTTOM
            } else if left {
                HTLEFT
            } else {
                HTRIGHT
            }
        };
        Some(LRESULT(hit as isize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_screen(hwnd: HWND) -> (POINT, [u32; 2]) {
        let mut origin = POINT::default();
        // SAFETY: query only the test's own hidden PMv2 window.
        unsafe { ClientToScreen(hwnd, &mut origin) }.ok().unwrap();
        (origin, client_extent(hwnd).unwrap())
    }

    #[test]
    fn custom_frame_reflows_once_and_a_fixed_window_tracks_its_natural_extent() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let mut source = crate::test_support::window(false, 1);
        // SAFETY: only the isolated viewer window is inspected.
        source.monitor_dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        source.geometry.client = [4, 31, 512, 346];
        source.frame = Some(STANDARD);
        viewer.configure_mapping(43, &source).unwrap();
        drain_routed();
        let custom = WindowFrame {
            system_caption: false,
            ..STANDARD
        };
        source.frame = Some(custom);
        source.geometry.client[1] = 1;
        viewer.sync_source_frame(&source).unwrap();
        let sizes = || {
            drain_routed()
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::Viewport { current, .. } => Some(current.size),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sizes(), [[508, 315]]);
        viewer.sync_source_frame(&source).unwrap();
        assert!(sizes().is_empty());
        source.frame = Some(WindowFrame {
            can_resize: false,
            ..custom
        });
        source.geometry.client[2] += 10;
        source.geometry.client[3] += 5;
        viewer.sync_source_frame(&source).unwrap();
        assert_eq!(client_extent(viewer.hwnd).unwrap(), [518, 350]);
        assert_eq!(sizes(), [[518, 350]]);
        source.geometry.client[2] -= 20;
        viewer.sync_source_frame(&source).unwrap();
        assert_eq!(sizes(), [[498, 350]]);
        viewer.sync_source_frame(&source).unwrap();
        assert!(sizes().is_empty());
    }

    #[test]
    fn changing_decoration_keeps_client_pixels_and_maps_the_source_controls() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let hwnd = viewer.hwnd();
        let mut source = crate::test_support::window(false, 1);
        source.geometry.client = [30, 55, 510, 295];
        // SAFETY: read only the DPI, style and rectangles of this hidden HWND.
        source.monitor_dpi = unsafe { GetDpiForWindow(hwnd) };
        viewer.configure_mapping(5, &source).unwrap();
        let baseline = client_screen(hwnd);
        assert_eq!(baseline.1, [480, 240]);
        drain_routed();

        let custom = WindowFrame {
            system_caption: false,
            ..STANDARD
        };
        viewer.update_frame(Some(custom)).unwrap();
        assert_eq!(client_screen(hwnd), baseline);
        let (origin, _) = baseline;
        // Query the real window procedure so an accidental fall-through to
        // DefWindowProc cannot turn the top row of video into a sizing grip.
        let hit = |x: i32, y: i32| {
            let xy = u32::from((origin.x + x) as u16) | (u32::from((origin.y + y) as u16) << 16);
            // SAFETY: a scalar hit-test query to this thread's hidden root.
            unsafe { SendMessageW(hwnd, WM_NCHITTEST, None, Some(LPARAM(xy as i32 as isize))) }.0
        };
        let mut outer = RECT::default();
        // SAFETY: read the live test HWND into a stack-owned RECT.
        unsafe { GetWindowRect(hwnd, &mut outer) }.unwrap();
        assert_eq!(origin.y - outer.top, 0);
        assert_eq!(hit(60, 0), HTCLIENT as isize);
        assert_eq!(hit(-1, 60), HTLEFT as isize);

        viewer
            .update_frame(Some(WindowFrame {
                can_resize: false,
                can_maximize: false,
                ..custom
            }))
            .unwrap();
        assert_eq!(client_screen(hwnd), baseline);
        assert_eq!(hit(-1, 60), HTBORDER as isize);
        assert!(!viewer.handles_hit(WindowHit::Top));
        assert!(viewer.handles_hit(WindowHit::Caption));
        // SAFETY: inspect the current style of the same test HWND.
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        assert_eq!(
            style & (WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX).0,
            WS_MINIMIZEBOX.0
        );
        viewer.update_frame(None).unwrap();
        assert_eq!(client_screen(hwnd), baseline);
        assert_eq!(hit(-1, 60), HTBORDER as isize);
        viewer.update_frame(Some(STANDARD)).unwrap();
        // SAFETY: the test still owns both hwnd and outer.
        unsafe { GetWindowRect(hwnd, &mut outer) }.unwrap();
        assert!(origin.y - outer.top > 1);
        assert!(
            !drain_routed()
                .iter()
                .any(|(_, e)| matches!(e, Event::Viewport { .. }))
        );
    }

    #[test]
    fn native_frame_double_click_matches_only_stationary_same_hit_taps() {
        let t0 = std::time::Instant::now();
        let outer = [100, 80, 900, 680];
        let max_time = std::time::Duration::from_millis(500);
        let max_delta = [8, 8];
        for hit in [WindowHit::Caption, WindowHit::Top, WindowHit::Bottom] {
            let first = NativeFrameClick {
                attachment: 7,
                hit,
                screen: [420, 84],
                down_at: t0,
                outer,
                zoomed: false,
            };
            assert!(matches_double_click(
                first,
                7,
                hit,
                [424, 88],
                t0 + std::time::Duration::from_millis(180),
                outer,
                false,
                max_time,
                max_delta,
            ));
            // Moved outside spatial tolerance.
            assert!(!matches_double_click(
                first,
                7,
                hit,
                [435, 84],
                t0 + std::time::Duration::from_millis(180),
                outer,
                false,
                max_time,
                max_delta,
            ));
            // Exceeded double-click time.
            assert!(!matches_double_click(
                first,
                7,
                hit,
                [420, 84],
                t0 + std::time::Duration::from_millis(600),
                outer,
                false,
                max_time,
                max_delta,
            ));
            // Window moved or resized between clicks (click #1 was a drag).
            assert!(!matches_double_click(
                first,
                7,
                hit,
                [420, 84],
                t0 + std::time::Duration::from_millis(150),
                [120, 80, 920, 680],
                false,
                max_time,
                max_delta,
            ));
            // Window maximized/restored between clicks.
            assert!(!matches_double_click(
                first,
                7,
                hit,
                [420, 84],
                t0 + std::time::Duration::from_millis(150),
                outer,
                true,
                max_time,
                max_delta,
            ));
            // Different attachment.
            assert!(!matches_double_click(
                first,
                8,
                hit,
                [420, 84],
                t0 + std::time::Duration::from_millis(150),
                outer,
                false,
                max_time,
                max_delta,
            ));
        }
        // Mismatched hit zone (Top -> Caption) must not double-click.
        let top = NativeFrameClick {
            attachment: 7,
            hit: WindowHit::Top,
            screen: [420, 82],
            down_at: t0,
            outer,
            zoomed: false,
        };
        assert!(!matches_double_click(
            top,
            7,
            WindowHit::Caption,
            [420, 84],
            t0 + std::time::Duration::from_millis(150),
            outer,
            false,
            max_time,
            max_delta,
        ));
        // Non-double-click hits never match.
        for hit in [
            WindowHit::Left,
            WindowHit::Right,
            WindowHit::TopLeft,
            WindowHit::Client,
            WindowHit::Other,
        ] {
            let first = NativeFrameClick {
                attachment: 7,
                hit,
                screen: [100, 200],
                down_at: t0,
                outer,
                zoomed: false,
            };
            assert!(!matches_double_click(
                first,
                7,
                hit,
                [100, 200],
                t0 + std::time::Duration::from_millis(100),
                outer,
                false,
                max_time,
                max_delta,
            ));
        }
    }

    #[test]
    fn viewer_consumes_double_click_once_and_resets_for_triple_click() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let t0 = std::time::Instant::now();
        viewer.record_native_frame_click(5, WindowHit::Caption, [300, 20], t0);
        assert!(viewer.consume_native_frame_double_click(
            5,
            WindowHit::Caption,
            [302, 22],
            t0 + std::time::Duration::from_millis(160),
        ));
        // Triple-click must not re-fire without a fresh first click.
        assert!(!viewer.consume_native_frame_double_click(
            5,
            WindowHit::Caption,
            [302, 22],
            t0 + std::time::Duration::from_millis(240),
        ));
        // Clear removes pending click.
        viewer.record_native_frame_click(5, WindowHit::Top, [300, 2], t0);
        viewer.clear_native_frame_click();
        assert!(!viewer.consume_native_frame_double_click(
            5,
            WindowHit::Top,
            [300, 2],
            t0 + std::time::Duration::from_millis(100),
        ));
    }

    #[test]
    fn restored_custom_frame_preserves_outer_bounds_without_top_shift() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let saved = crate::desktop_resume::WindowPosition {
            frame: None,
            bounds: [120, 80, 920, 680],
            maximized: false,
            minimized: false,
        };
        let (viewer, configured) = Viewer::for_mapping(Some(saved), Some(42)).unwrap();
        assert!(configured);
        let custom = WindowFrame {
            system_caption: false,
            can_minimize: true,
            can_maximize: true,
            can_resize: true,
        };
        viewer.update_frame(Some(custom)).unwrap();
        let mut outer = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: read-only geometry queries on the test thread's owned HWND.
        unsafe {
            GetWindowRect(viewer.hwnd, &mut outer).unwrap();
            GetClientRect(viewer.hwnd, &mut client).unwrap();
            assert!(ClientToScreen(viewer.hwnd, &mut origin).as_bool());
        }
        assert_eq!(
            [outer.left, outer.top, outer.right, outer.bottom],
            saved.bounds,
            "switching from placeholder STANDARD to custom frame must preserve restored outer bounds"
        );
        assert_eq!(
            origin.y, outer.top,
            "custom-frame client top must align flush with outer top with zero caption gap"
        );

        // Also verify pre-maximized restored window with late custom-frame hint
        // preserves rcNormalPosition and aligns client top flush with work.top.
        let saved_max = crate::desktop_resume::WindowPosition {
            frame: None,
            bounds: [120, 80, 920, 680],
            maximized: true,
            minimized: false,
        };
        let (max_viewer, max_configured) = Viewer::for_mapping(Some(saved_max), Some(43)).unwrap();
        assert!(max_configured);
        max_viewer.update_frame(Some(custom)).unwrap();
        let mut max_origin = POINT::default();
        let work = work_area(max_viewer.hwnd).unwrap();
        // SAFETY: read-only geometry queries on the test thread's owned HWND.
        unsafe {
            assert!(IsZoomed(max_viewer.hwnd).as_bool());
            assert!(ClientToScreen(max_viewer.hwnd, &mut max_origin).as_bool());
        }
        assert_eq!(
            [max_origin.x, max_origin.y],
            [work.left, work.top],
            "maximized custom-frame client must land flush on work area with zero top gap"
        );
        let readback = max_viewer.position().unwrap();
        assert!(readback.maximized);
        assert_eq!(readback.bounds, saved_max.bounds);
    }

    #[test]
    fn app_fullscreen_preserves_known_custom_frame_across_transient_none_hints() {
        let _classes = VIEWER_CLASS.lock().unwrap();
        let viewer = Viewer::new(true, true).unwrap();
        let custom = WindowFrame {
            system_caption: false,
            ..STANDARD
        };
        let mut source = crate::test_support::window(false, 1);
        // SAFETY: read-only DPI query on this test's hidden HWND.
        source.monitor_dpi = unsafe { GetDpiForWindow(viewer.hwnd) };
        source.geometry.client = [0, 0, 640, 480];
        source.frame = Some(custom);
        viewer.configure_mapping(51, &source).unwrap();
        assert!(viewer.has_hidden_caption());

        // Enter app-fullscreen and deliver transient `None` frame hints (as can
        // happen during a resolution/DPI transition); known custom chrome must
        // never be downgraded back to `None` (`STANDARD`).
        source.fullscreen = true;
        source.frame = None;
        viewer.sync_source_frame(&source).unwrap();
        viewer.update_frame(None).unwrap();
        assert!(
            viewer.has_hidden_caption(),
            "transient None during app-fullscreen must not erase known custom frame"
        );

        // Exiting app-fullscreen while frame is still None keeps custom chrome.
        source.fullscreen = false;
        viewer.sync_source_frame(&source).unwrap();
        assert!(viewer.has_hidden_caption());
    }
}
