//! Window identity and placement are independent of the image delivery order.
use serde::{Deserialize, Serialize};

pub const MAX_SURFACES: usize = 32;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceKey {
    pub id: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceInfo {
    pub key: SurfaceKey,
    pub pid: u32,
    pub hwnd: u64,
    pub owner: u64,
    /// Physical image rectangle relative to the main APP's client origin.
    /// Negative coordinates and content beyond the main APP remain visible.
    pub rect: [i32; 4],
    pub dpi: u32,
    pub title: String,
    pub enabled: bool,
    pub no_activate: bool,
    pub focused: bool,
    pub ready: bool,
    pub maximized: bool,
}

/// Resolve each image in its owner's coordinate space. A maximized image is
/// fitted completely inside the client's work area, never offset by its remote
/// monitor origin. Its menus inherit that transform instead of the root's.
pub fn local_rect(
    info: &SurfaceInfo,
    roster: &[SurfaceInfo],
    root: [i32; 4],
    root_size: [u32; 2],
    work: [i32; 4],
) -> [i32; 4] {
    fn resolve(
        info: &SurfaceInfo,
        roster: &[SurfaceInfo],
        root: [i32; 4],
        root_size: [u32; 2],
        work: [i32; 4],
        depth: usize,
    ) -> [i32; 4] {
        let width = (info.rect[2] - info.rect[0]).max(1);
        let height = (info.rect[3] - info.rect[1]).max(1);
        if info.maximized {
            let scale = (f64::from(work[2] - work[0]) / f64::from(width))
                .min(f64::from(work[3] - work[1]) / f64::from(height));
            let w = (f64::from(width) * scale).round().max(1.0) as i32;
            let h = (f64::from(height) * scale).round().max(1.0) as i32;
            let x = work[0] + (work[2] - work[0] - w) / 2;
            return [x, work[1], x + w, work[1] + h];
        }
        let owner = (depth < roster.len())
            .then(|| {
                roster
                    .iter()
                    .find(|p| p.hwnd == info.owner && p.key.id != info.key.id)
            })
            .flatten();
        let (source, target) = if let Some(owner) = owner {
            (
                owner.rect,
                resolve(owner, roster, root, root_size, work, depth + 1),
            )
        } else {
            ([0, 0, root_size[0] as i32, root_size[1] as i32], root)
        };
        let sx = f64::from(target[2] - target[0]) / f64::from((source[2] - source[0]).max(1));
        let sy = f64::from(target[3] - target[1]) / f64::from((source[3] - source[1]).max(1));
        let x = target[0] + (f64::from(info.rect[0] - source[0]) * sx).round() as i32;
        let y = target[1] + (f64::from(info.rect[1] - source[1]) * sy).round() as i32;
        [
            x,
            y,
            x + (f64::from(width) * sx).round().max(1.0) as i32,
            y + (f64::from(height) * sy).round().max(1.0) as i32,
        ]
    }
    resolve(info, roster, root, root_size, work, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn window() -> SurfaceInfo {
        SurfaceInfo {
            key: SurfaceKey {
                id: 1,
                generation: 1,
            },
            pid: 1,
            hwnd: 2,
            owner: 1,
            rect: [-220, -258, 3620, 1806],
            dpi: 192,
            title: String::new(),
            enabled: true,
            no_activate: false,
            focused: true,
            ready: true,
            maximized: true,
        }
    }
    #[test]
    fn maximize_uses_local_work_area_and_restore_returns_to_owner() {
        let mut w = window();
        let root = [600, 400, 2200, 1400];
        let work = [-3840, 0, 0, 2064];
        assert_eq!(local_rect(&w, &[], root, [1600, 1000], work), work);
        let smaller = local_rect(&w, &[], root, [1600, 1000], [0, 0, 1920, 1080]);
        assert_eq!(smaller, [0, 0, 1920, 1032]);
        w.maximized = false;
        w.rect = [100, 50, 900, 550];
        assert_eq!(
            local_rect(&w, &[], root, [1600, 1000], work),
            [700, 450, 1500, 950]
        );
    }
    #[test]
    fn menu_tracks_maximized_owner_even_when_scene_is_front_to_back() {
        let owner = window();
        let mut menu = owner.clone();
        menu.key.id = 2;
        menu.hwnd = 3;
        menu.owner = 2;
        menu.maximized = false;
        menu.rect = [-120, -158, 80, 42];
        let roster = [menu.clone(), owner];
        assert_eq!(
            local_rect(
                &menu,
                &roster,
                [600, 400, 2200, 1400],
                [1600, 1000],
                [0, 0, 1920, 1032]
            ),
            [50, 50, 150, 150]
        );
    }
}
