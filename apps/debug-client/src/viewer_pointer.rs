//! A captured mouse message and the surface under the pointer can belong to
//! different windows. Resolve both at dispatch, while their images are current.
use super::{Crop, client_extent, current, popup, state};
use crate::drag::PressOrigin;
use anyremote_session::{
    MappedPointerPoint,
    media::{VideoHeader, ViewMapping},
};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Gdi::{ClientToScreen, ScreenToClient},
    },
    UI::WindowsAndMessaging::{
        GA_ROOT, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetWindow, GetWindowLongPtrW,
        GetWindowRect, IsIconic, IsWindowVisible, WS_EX_LAYERED, WS_EX_TRANSPARENT,
        WindowFromPoint,
    },
};

#[derive(Clone, Copy, Default)]
pub(crate) struct SurfacePoint {
    pub(super) route: Option<(u64, u64)>,
    pub(super) point: Option<[i32; 2]>,
    pub(super) signed: Option<[i32; 2]>,
    pub press: u64,
    pub contact: u64,
    pub down_at: Option<std::time::Instant>,
    pub screen: Option<[i32; 2]>,
    /// The real, visible destination on this session's viewer thread. An
    /// unrelated local window, another remote or a letterbox has no landing.
    pub landing: Option<MappedPointerPoint>,
    pub origin: Option<PressOrigin>,
    pub(crate) buttons: usize,
    pub modified: bool,
}

fn image_point(crop: Crop, local: [i32; 2], size: [u32; 2]) -> Option<[i32; 2]> {
    crop.point(local, size)
        .or_else(|| popup::image_point(local, crop, size))
}

fn is_passthrough_window(hwnd: HWND) -> bool {
    state::registered(hwnd).is_some_and(|owner| owner.drag_passthrough.get())
}

fn resolve_non_passthrough_hit(screen: POINT, hit: HWND) -> HWND {
    resolve_hit_excluding(screen, hit, HWND::default())
}

pub(super) fn resolve_hit_excluding(screen: POINT, hit: HWND, exclude_root: HWND) -> HWND {
    let skip_hit = hit.0.is_null()
        || is_passthrough_window(hit)
        || (!exclude_root.0.is_null()
            // SAFETY: read-only root ancestor query for hit window comparison.
            && unsafe { GetAncestor(hit, GA_ROOT) } == exclude_root);
    if !skip_hit {
        return hit;
    }
    // A moving/newly born window marks itself drag_passthrough (or is explicitly
    // excluded) so it never obscures real landing surfaces underneath (such as
    // a sibling browser window's tab strip).
    // SAFETY: read-only z-order walk on this desktop starting below hit's root.
    unsafe {
        let mut cursor = if hit.0.is_null() {
            exclude_root
        } else {
            GetAncestor(hit, GA_ROOT)
        };
        if cursor.0.is_null() {
            return HWND::default();
        }
        for _ in 0..4096 {
            let Ok(next) = GetWindow(cursor, GW_HWNDNEXT) else {
                break;
            };
            if next.0.is_null() {
                break;
            }
            cursor = next;
            if !exclude_root.0.is_null() && cursor == exclude_root {
                continue;
            }
            if !IsWindowVisible(cursor).as_bool() || IsIconic(cursor).as_bool() {
                continue;
            }
            let ex_style = GetWindowLongPtrW(cursor, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TRANSPARENT.0) != 0 && (ex_style & WS_EX_LAYERED.0) != 0 {
                continue;
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                cursor,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                continue;
            }
            let mut rect = RECT::default();
            if GetWindowRect(cursor, &mut rect).is_err() {
                continue;
            }
            if screen.x < rect.left
                || screen.x >= rect.right
                || screen.y < rect.top
                || screen.y >= rect.bottom
            {
                continue;
            }
            if is_passthrough_window(cursor) {
                continue;
            }
            return cursor;
        }
    }
    HWND::default()
}

fn landing(screen: POINT, hit: HWND) -> Option<MappedPointerPoint> {
    let hit = resolve_non_passthrough_hit(screen, hit);
    let owner = state::registered(hit)?;
    if owner.drag_passthrough.get() {
        return None;
    }
    let primary = owner.primary.get();
    // A native caption or resize hit can name the root while the same pixel is
    // inside the presented source. The image bounds below still apply.
    // SAFETY: both handles belong to this viewer thread.
    let root = unsafe { GetAncestor(primary, GA_ROOT) };
    if hit != primary && !owner.popup.is_surface(hit) && hit != root {
        return None;
    }
    let mut p = screen;
    // SAFETY: the registered primary is owned by this thread. All Win32
    // conversions use the same physical screen space as the capture sample.
    unsafe { ScreenToClient(primary, &mut p) }
        .as_bool()
        .then_some(())?;
    let _scope = owner.enter();
    let extent = client_extent(primary).ok()?;
    let presented = owner.presented.borrow();
    let picture = presented.as_ref()?;
    let (_, _, surfaces) = picture.scene.window()?;
    let point = image_point(picture.crop, [p.x, p.y], extent)?;
    if !crate::input_gate::in_client(point, picture.size, surfaces) {
        return None;
    }
    Some(MappedPointerPoint {
        attachment: picture.attachment,
        mapping_id: picture.mapping,
        point,
    })
}

pub(crate) fn window_client_point(screen: POINT, hit: HWND) -> Option<(u64, [i32; 2])> {
    let owner = state::registered(hit)?;
    let primary = owner.primary.get();
    // SAFETY: both handles belong to this viewer thread.
    let root = unsafe { GetAncestor(primary, GA_ROOT) };
    if hit != primary && !owner.popup.is_surface(hit) && hit != root {
        return None;
    }
    let mut p = screen;
    // SAFETY: the registered primary is owned by this thread.
    unsafe { ScreenToClient(primary, &mut p) }
        .as_bool()
        .then_some(())?;
    let _scope = owner.enter();
    let extent = client_extent(primary).ok()?;
    let presented = owner.presented.borrow();
    let picture = presented.as_ref()?;
    let (_, geometry, _) = picture.scene.window()?;
    let point = image_point(picture.crop, [p.x, p.y], extent)
        .or_else(|| picture.crop.signed_point([p.x, p.y], extent))?;
    let client_w = (i64::from(geometry.client[2]) - i64::from(geometry.client[0])).max(1);
    let client_h = (i64::from(geometry.client[3]) - i64::from(geometry.client[1])).max(1);
    let cx =
        i64::from(point[0]) + i64::from(geometry.capture_origin[0]) - i64::from(geometry.client[0]);
    let cy =
        i64::from(point[1]) + i64::from(geometry.capture_origin[1]) - i64::from(geometry.client[1]);
    let clamped_x = i32::try_from(cx.clamp(0, client_w - 1)).ok()?;
    let clamped_y = i32::try_from(cy.clamp(0, client_h - 1)).ok()?;
    Some((picture.attachment, [clamped_x, clamped_y]))
}

impl SurfacePoint {
    pub(super) fn capture(hwnd: HWND, local: [i32; 2], keys: WPARAM, down: bool) -> Self {
        let owner = current();
        let presented = owner.presented.borrow();
        let route = presented.as_ref().map(|p| (p.attachment, p.mapping));
        let crop = presented.as_ref().map(|p| p.crop);
        let desktop = presented
            .as_ref()
            .is_some_and(|p| matches!(p.scene, ViewMapping::Desktop { .. }));
        let extent = client_extent(hwnd).ok();
        let mut screen = POINT {
            x: local[0],
            y: local[1],
        };
        // SAFETY: hwnd is the owned surface that received this mouse message.
        let screen = unsafe { ClientToScreen(hwnd, &mut screen) }
            .as_bool()
            .then_some(screen);
        // Mouse capture can deliver messages even over a different local window.
        // A desktop video only represents the pixels visible on that surface.
        let hit = screen
            // SAFETY: read-only hit test at the message's physical screen point.
            .map(|p| unsafe { WindowFromPoint(p) })
            .unwrap_or_default();
        let active_drag = (keys.0 & 0x73 != 0) || (!down && owner.contact.get() != 0);
        let point = if desktop {
            crop.filter(|_| hit == hwnd || active_drag)
                .and_then(|c| {
                    if hit == hwnd {
                        c.point(local, extent?)
                    } else {
                        // Clamp active drag motion/release at the monitor edge
                        // (e.g. touching the top connection bar or crossing to
                        // a second local monitor) instead of abandoning the drag.
                        image_point(c, local, extent?)
                    }
                })
        } else {
            crop.and_then(|c| image_point(c, local, extent?))
        };
        let signed = if desktop {
            point
        } else {
            point.or_else(|| crop?.signed_point(local, extent?))
        };
        let origin = match (down, screen, point, crop, extent) {
            (true, Some(p), Some(image), Some(crop), Some(extent)) if !extent.contains(&0) => {
                let press = PressOrigin {
                    screen: [p.x, p.y],
                    local,
                    image,
                    pixels: crop.size,
                    extent,
                };
                if crop.point(local, extent).is_none() {
                    popup::press_origin(press, crop)
                } else {
                    Some(press)
                }
            }
            _ => None,
        };
        Self {
            screen: screen.map(|p| [p.x, p.y]),
            origin,
            landing: screen.and_then(|p| landing(p, hit)),
            buttons: keys.0 & 0x73, // MK_LBUTTON, RBUTTON, MBUTTON and the two X buttons
            modified: keys.0 & 0x0c != 0, // MK_SHIFT | MK_CONTROL
            press: owner.left_press.get().map_or(0, |(press, _)| press),
            contact: owner.contact.get(),
            down_at: down.then(std::time::Instant::now),
            route,
            point,
            signed,
        }
    }
    pub(super) fn can_replace_hover(&self, next: &Self) -> bool {
        let surface = |p: &Self| p.landing.map(|h| (h.attachment, h.mapping_id));
        self.buttons == 0
            && next.buttons == 0
            && self.contact == 0
            && next.contact == 0
            && self.route == next.route
            && surface(self) == surface(next)
    }
    pub fn in_frame(self, frame: &VideoHeader) -> Option<[i32; 2]> {
        (self.route == Some((frame.attachment, frame.mapping_id)))
            .then_some(self.point)
            .flatten()
    }
    pub fn signed_in_frame(self, frame: &VideoHeader) -> Option<[i32; 2]> {
        (self.route == Some((frame.attachment, frame.mapping_id)))
            .then_some(self.signed)
            .flatten()
    }
    pub(crate) fn fallback_point(self) -> Option<[i32; 2]> {
        self.point.or(self.signed)
    }

    #[cfg(test)]
    pub(crate) fn test_drag_sample(
        press: u64,
        screen: [i32; 2],
        landing: Option<MappedPointerPoint>,
    ) -> Self {
        Self {
            press,
            contact: press,
            screen: Some(screen),
            landing,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn test_surface_sample(
        header: &VideoHeader,
        point: [i32; 2],
        contact: u64,
        buttons: usize,
    ) -> Self {
        Self {
            route: Some((header.attachment, header.mapping_id)),
            point: Some(point),
            signed: Some(point),
            press: contact,
            contact,
            down_at: None,
            screen: Some(point),
            landing: Some(MappedPointerPoint {
                attachment: header.attachment,
                mapping_id: header.mapping_id,
                point,
            }),
            origin: Some(PressOrigin {
                screen: point,
                local: point,
                image: point,
                pixels: header.size,
                extent: header.size,
            }),
            buttons,
            modified: false,
        }
    }
}
