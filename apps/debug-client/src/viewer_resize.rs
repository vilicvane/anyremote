//! Pure remote-driven border resize for mapped application windows.
//!
//! During an interactive border/corner drag, the local container HWND never
//! resizes ahead of the remote video stream. Instead, pointer motion only
//! forwards the target client viewport to the remote host, and each arriving
//! decoded 1:1 frame updates the local container HWND (anchored to the
//! stationary edge/corner) in lockstep with DXGI presentation.
use super::{Event, LocalViewport, client_extent, current, enqueue, thumbnail, work_area};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::KeyboardAndMouse::{GetCapture, GetFocus, ReleaseCapture, SetCapture, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::PCWSTR,
};

const MIN_CLIENT_W: u32 = 120;
const MIN_CLIENT_H: u32 = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResizeAnchor {
    pub attachment: u64,
    pub edge: u32,
    pub outer: [i32; 4],
    pub extra: [i32; 2],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RemoteResize {
    pub anchor: ResizeAnchor,
    pub start_cursor: [i32; 2],
    pub original_client: [u32; 2],
    pub min_client: [u32; 2],
    pub max_client: [u32; 2],
    pub dpi: u32,
    pub last_sent: [u32; 2],
    pub click_origin: Option<(anyremote_session::WindowHit, std::time::Instant)>,
}

pub(super) fn is_resize_hit(hit: u32) -> bool {
    matches!(
        hit,
        HTLEFT | HTRIGHT | HTTOP | HTBOTTOM | HTTOPLEFT | HTTOPRIGHT | HTBOTTOMLEFT | HTBOTTOMRIGHT
    )
}

pub(super) fn cursor_for_hit(hit: u32) -> PCWSTR {
    match hit {
        HTLEFT | HTRIGHT => IDC_SIZEWE,
        HTTOP | HTBOTTOM => IDC_SIZENS,
        HTTOPLEFT | HTBOTTOMRIGHT => IDC_SIZENWSE,
        HTTOPRIGHT | HTBOTTOMLEFT => IDC_SIZENESW,
        _ => IDC_ARROW,
    }
}

pub(super) fn apply_resize_cursor(hit: u32) {
    // SAFETY: LR_SHARED system cursor handle is owned by Windows and never destroyed.
    unsafe {
        if let Ok(handle) = LoadImageW(None, cursor_for_hit(hit), IMAGE_CURSOR, 0, 0, LR_SHARED)
            && !handle.0.is_null()
        {
            SetCursor(Some(HCURSOR(handle.0)));
        }
    }
}

impl RemoteResize {
    pub(super) fn target_client(&self, cursor: [i32; 2]) -> [u32; 2] {
        let dx = cursor[0] - self.start_cursor[0];
        let dy = cursor[1] - self.start_cursor[1];
        if dx == 0 && dy == 0 {
            return self.original_client;
        }
        let [mut l, mut t, mut r, mut b] = self.anchor.outer;
        match self.anchor.edge {
            HTLEFT => l += dx,
            HTRIGHT => r += dx,
            HTTOP => t += dy,
            HTBOTTOM => b += dy,
            HTTOPLEFT => {
                l += dx;
                t += dy;
            }
            HTTOPRIGHT => {
                r += dx;
                t += dy;
            }
            HTBOTTOMLEFT => {
                l += dx;
                b += dy;
            }
            HTBOTTOMRIGHT => {
                r += dx;
                b += dy;
            }
            _ => {}
        }
        let client_w = (r - l - self.anchor.extra[0])
            .max(self.min_client[0] as i32)
            .min(self.max_client[0] as i32) as u32;
        let client_h = (b - t - self.anchor.extra[1])
            .max(self.min_client[1] as i32)
            .min(self.max_client[1] as i32) as u32;
        [client_w, client_h]
    }
}

pub(super) fn anchored_outer_rect(anchor: ResizeAnchor, client_size: [u32; 2]) -> [i32; 4] {
    let outer_w = client_size[0] as i32 + anchor.extra[0];
    let outer_h = client_size[1] as i32 + anchor.extra[1];
    let drag_left = matches!(anchor.edge, HTLEFT | HTTOPLEFT | HTBOTTOMLEFT);
    let drag_top = matches!(anchor.edge, HTTOP | HTTOPLEFT | HTTOPRIGHT);
    let (l, r) = if drag_left {
        (anchor.outer[2] - outer_w, anchor.outer[2])
    } else {
        (anchor.outer[0], anchor.outer[0] + outer_w)
    };
    let (t, b) = if drag_top {
        (anchor.outer[3] - outer_h, anchor.outer[3])
    } else {
        (anchor.outer[1], anchor.outer[1] + outer_h)
    };
    [l, t, r, b]
}

pub(super) fn start(hwnd: HWND, hit: u32, cursor_screen: [i32; 2]) -> bool {
    start_with_click(hwnd, hit, cursor_screen, None)
}

pub(super) fn start_with_click(
    hwnd: HWND,
    hit: u32,
    cursor_screen: [i32; 2],
    click_origin: Option<(anyremote_session::WindowHit, std::time::Instant)>,
) -> bool {
    if !is_resize_hit(hit) {
        return false;
    }
    if current().frame.get().is_some_and(|f| !f.can_resize) {
        return false;
    }
    let Some(view) = current().mapped_view.get() else {
        return false;
    };
    // SAFETY: queries and capture belong to this GUI thread's live mapped HWND.
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return false;
        }
        let Ok(client) = client_extent(hwnd) else {
            return false;
        };
        if client.contains(&0) {
            return false;
        }
        let extra = [
            (outer.right - outer.left) - client[0] as i32,
            (outer.bottom - outer.top) - client[1] as i32,
        ];
        let mut frame_rect = RECT::default();
        let dpi = super::GetDpiForWindow(hwnd).max(1);
        let inv = if super::frame::outer_rect(hwnd, &mut frame_rect, dpi).is_ok() {
            super::frame::invisible_insets(hwnd, &frame_rect)
        } else {
            [0, 0, 0, 0]
        };
        let visible_extra = [
            (extra[0] - inv[0] - inv[2]).max(0),
            (extra[1] - inv[1] - inv[3]).max(0),
        ];
        let max_client = work_area(hwnd)
            .map(|work| {
                [
                    ((work.right - work.left) - visible_extra[0])
                        .max(client[0] as i32)
                        .clamp(MIN_CLIENT_W as i32, 8192) as u32,
                    ((work.bottom - work.top) - visible_extra[1])
                        .max(client[1] as i32)
                        .clamp(MIN_CLIENT_H as i32, 8192) as u32,
                ]
            })
            .unwrap_or([8192, 8192]);
        let anchor = ResizeAnchor {
            attachment: view.attachment,
            edge: hit,
            outer: [outer.left, outer.top, outer.right, outer.bottom],
            extra,
        };
        current().remote_resize.set(Some(RemoteResize {
            anchor,
            start_cursor: cursor_screen,
            original_client: client,
            min_client: [MIN_CLIENT_W, MIN_CLIENT_H],
            max_client,
            dpi: view.dpi,
            last_sent: client,
            click_origin,
        }));
        current().resize_anchor.set(Some(anchor));
        if GetForegroundWindow() != hwnd {
            let _ = SetForegroundWindow(hwnd);
        }
        SetCapture(hwnd);
        apply_resize_cursor(hit);
        enqueue(Event::Focus(false));
    }
    true
}

pub(super) fn target_viewport(attachment: u64) -> Option<LocalViewport> {
    current()
        .remote_resize
        .get()
        .filter(|r| r.anchor.attachment == attachment)
        .map(|r| LocalViewport {
            size: r.last_sent,
            dpi: r.dpi,
        })
}

pub(super) fn on_move(hwnd: HWND, client_pt: [i32; 2]) {
    let Some(mut state) = current().remote_resize.get() else {
        return;
    };
    let mut screen = POINT::default();
    // SAFETY: GetCursorPos reads physical screen coordinates on this PMv2
    // thread, immune to top-left HWND moves during HTLEFT/HTTOP drags.
    if unsafe { GetCursorPos(&mut screen) }.is_err() {
        screen = POINT {
            x: client_pt[0],
            y: client_pt[1],
        };
        // SAFETY: fallback converts this captured root HWND's client coordinates.
        if !unsafe { ClientToScreen(hwnd, &mut screen) }.as_bool() {
            return;
        }
    }
    apply_resize_cursor(state.anchor.edge);
    let target = state.target_client([screen.x, screen.y]);
    if target != state.last_sent {
        state.last_sent = target;
        current().remote_resize.set(Some(state));
        let next = LocalViewport {
            size: target,
            dpi: state.dpi,
        };
        if let Some(mut view) = current().mapped_view.get() {
            view.last_viewport = Some(next);
            current().mapped_view.set(Some(view));
        }
        enqueue(Event::Viewport {
            attachment: state.anchor.attachment,
            current: next,
        });
    }
}

pub(super) fn finish(hwnd: HWND, cancelled: bool) {
    let Some(state) = current().remote_resize.take() else {
        return;
    };
    // SAFETY: releases capture owned by this GUI thread's live root HWND.
    unsafe {
        if GetCapture() == hwnd {
            current().releasing_capture.set(true);
            let _ = ReleaseCapture();
            current().releasing_capture.set(false);
        }
    }
    if cancelled {
        let next = LocalViewport {
            size: state.original_client,
            dpi: state.dpi,
        };
        if let Some(mut view) = current().mapped_view.get() {
            view.last_viewport = Some(next);
            current().mapped_view.set(Some(view));
        }
        enqueue(Event::Viewport {
            attachment: state.anchor.attachment,
            current: next,
        });
    } else if state.last_sent == state.original_client {
        // Border click without movement sent no viewport update; clear anchor now.
        current().resize_anchor.set(None);
        if let Some((hit, pressed_at)) = state.click_origin {
            super::frame::record_click(
                hwnd,
                state.anchor.attachment,
                hit,
                state.start_cursor,
                pressed_at,
            );
        }
    } else {
        super::frame::clear_click();
    }
    if cancelled {
        super::frame::clear_click();
    }
    // SAFETY: resume input focus if this mapped window is still foreground.
    unsafe {
        if current().mapped_view.get().is_some()
            && GetForegroundWindow() == hwnd
            && let Ok(surface) = GetWindow(hwnd, GW_CHILD)
        {
            if GetFocus() != surface {
                let _ = SetFocus(Some(surface));
            }
            if GetFocus() == surface {
                enqueue(Event::Focus(true));
            }
        }
    }
}

/// Synchronizes the local container HWND + video child surface to the exact
/// incoming remote 1:1 frame size immediately before DXGI Present so container
/// and pixels move in lockstep with zero exposed gap.
pub(super) fn sync_container_to_frame(hwnd: HWND, surface: HWND, attachment: u64, crop: [u32; 2]) {
    if crop.contains(&0) {
        return;
    }
    let Some(mut anchor) = current().resize_anchor.get() else {
        return;
    };
    if anchor.attachment != attachment {
        return;
    }
    // SAFETY: adjusts only this GUI thread's owned root and video child HWND.
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            current().resize_anchor.set(None);
            return;
        }
        let Ok(live) = client_extent(hwnd) else {
            return;
        };
        if live != crop {
            // Recompute outer frame delta in case DPI or caption style changed.
            let mut outer = RECT::default();
            if GetWindowRect(hwnd, &mut outer).is_ok() {
                anchor.extra = [
                    (outer.right - outer.left) - live[0] as i32,
                    (outer.bottom - outer.top) - live[1] as i32,
                ];
            }
            let [l, t, r, b] = anchored_outer_rect(anchor, crop);
            let previous = current().exact_video_resize.replace(true);
            let _ = SetWindowPos(
                hwnd,
                None,
                l,
                t,
                r - l,
                b - t,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            current().exact_video_resize.set(previous);
            let _ = MoveWindow(surface, 0, 0, crop[0] as i32, crop[1] as i32, false);
            if current().mapped_only.get() {
                thumbnail::sync(hwnd, crop, crop);
            }
            if current().remote_resize.get().is_none()
                && let Some(mut view) = current().mapped_view.get()
                && view.attachment == attachment
            {
                view.last_viewport = Some(LocalViewport {
                    size: crop,
                    dpi: view.dpi,
                });
                current().mapped_view.set(Some(view));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(edge: u32) -> RemoteResize {
        RemoteResize {
            anchor: ResizeAnchor {
                attachment: 1,
                edge,
                outer: [100, 50, 916, 658], // 816x608 outer
                extra: [16, 8],             // 800x600 client
            },
            start_cursor: [916, 658],
            original_client: [800, 600],
            min_client: [120, 80],
            max_client: [1920, 1080],
            dpi: 96,
            last_sent: [800, 600],
            click_origin: None,
        }
    }

    #[test]
    fn target_client_tracks_dragged_edges_and_clamps_bounds() {
        let right = sample(HTRIGHT);
        assert_eq!(right.target_client([1016, 700]), [900, 600]);
        assert_eq!(right.target_client([0, 658]), [120, 600]);

        let left = sample(HTLEFT);
        // Dragging left edge left by 100px increases width by 100px.
        assert_eq!(left.target_client([816, 658]), [900, 600]);

        let corner = sample(HTBOTTOMRIGHT);
        assert_eq!(corner.target_client([1116, 758]), [1000, 700]);
    }

    #[test]
    fn stationary_cursor_never_shrinks_already_tall_window() {
        let mut top = sample(HTTOP);
        top.start_cursor = [500, 2];
        top.original_client = [944, 1031];
        top.max_client = [1920, 1031];
        top.last_sent = [944, 1031];
        assert_eq!(top.target_client([500, 2]), [944, 1031]);
    }

    #[test]
    fn anchored_outer_rect_keeps_opposite_edge_stationary() {
        let right = sample(HTRIGHT).anchor;
        assert_eq!(anchored_outer_rect(right, [900, 600]), [100, 50, 1016, 658]);

        let left = sample(HTLEFT).anchor;
        // Right edge stays fixed at 916; left moves from 100 to 0.
        assert_eq!(anchored_outer_rect(left, [900, 600]), [0, 50, 916, 658]);

        let top_left = sample(HTTOPLEFT).anchor;
        // Bottom-right stays fixed at (916, 658).
        assert_eq!(
            anchored_outer_rect(top_left, [900, 700]),
            [0, -50, 916, 658]
        );
    }
}
