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
            self.resize_native_client(view, local.size, natural)?;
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

    pub(crate) fn update_frame(&self, frame: Option<WindowFrame>) -> Result<()> {
        let _scope = self.state.enter();
        // A mapping HWND is bound to one source for its lifetime. Minimized
        // sources and an in-progress DPI change can temporarily have no hint.
        let Some(new) = frame else { return Ok(()) };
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
            if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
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
}
