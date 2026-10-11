//! Instantaneous hover retention between the taskbar button and its flyout.
//!
//! The convex hull connects every pixel in the two rectangles, so a straight
//! diagonal move towards either end of a wide flyout does not dismiss it. This
//! is only a keep-open region: hit testing and forwarded input still require the
//! actual popup window and its opaque pixels. No grace period or timer is used.

use windows::Win32::Foundation::{POINT, RECT};

type Point = (i64, i64);

fn valid(rect: RECT) -> bool {
    rect.left < rect.right && rect.top < rect.bottom
}

fn contains(rect: RECT, point: POINT) -> bool {
    valid(rect)
        && point.x >= rect.left
        && point.x < rect.right
        && point.y >= rect.top
        && point.y < rect.bottom
}

fn corners(rect: RECT) -> [Point; 4] {
    // Windows rectangles exclude right/bottom. Use the centers of the last
    // covered pixels so a one-pixel boundary does not accidentally become live.
    let left = i64::from(rect.left);
    let top = i64::from(rect.top);
    let right = i64::from(rect.right) - 1;
    let bottom = i64::from(rect.bottom) - 1;
    [(left, top), (right, top), (right, bottom), (left, bottom)]
}

fn cross(origin: Point, a: Point, b: Point) -> i128 {
    // Differences can span the entire i32 desktop coordinate domain; their
    // product does not necessarily fit i64. Use exact arithmetic throughout.
    i128::from(a.0 - origin.0) * i128::from(b.1 - origin.1)
        - i128::from(a.1 - origin.1) * i128::from(b.0 - origin.0)
}

/// Whether a physical screen pixel belongs to either rectangle or their convex
/// connecting region. Empty/inverted rectangles contribute no region.
pub(crate) fn hover_contains(button: RECT, popup: Option<RECT>, point: POINT) -> bool {
    if contains(button, point) || popup.is_some_and(|rect| contains(rect, point)) {
        return true;
    }
    let Some(popup) = popup.filter(|rect| valid(*rect)) else {
        return false;
    };
    if !valid(button) {
        return false;
    }

    let mut vertices = [(0, 0); 8];
    vertices[..4].copy_from_slice(&corners(button));
    vertices[4..].copy_from_slice(&corners(popup));
    vertices.sort_unstable();
    let mut unique = 0;
    for index in 0..vertices.len() {
        if unique == 0 || vertices[index] != vertices[unique - 1] {
            vertices[unique] = vertices[index];
            unique += 1;
        }
    }
    if unique == 1 {
        return vertices[0] == (i64::from(point.x), i64::from(point.y));
    }

    // Andrew's monotone chain over at most eight vertices. A stack array avoids
    // allocating on every observed mouse movement. Remove collinear middles.
    let mut hull = [(0, 0); 16];
    let mut length = 0;
    for &vertex in &vertices[..unique] {
        while length >= 2 && cross(hull[length - 2], hull[length - 1], vertex) <= 0 {
            length -= 1;
        }
        hull[length] = vertex;
        length += 1;
    }
    let lower_length = length;
    for &vertex in vertices[..unique - 1].iter().rev() {
        while length > lower_length && cross(hull[length - 2], hull[length - 1], vertex) <= 0 {
            length -= 1;
        }
        hull[length] = vertex;
        length += 1;
    }
    // The last vertex repeats the first, including the two-point line case.
    let point = (i64::from(point.x), i64::from(point.y));
    if length == 3 {
        return cross(hull[0], hull[1], point) == 0
            && point.0 >= hull[0].0.min(hull[1].0)
            && point.0 <= hull[0].0.max(hull[1].0)
            && point.1 >= hull[0].1.min(hull[1].1)
            && point.1 <= hull[0].1.max(hull[1].1);
    }
    hull[..length]
        .windows(2)
        .all(|edge| cross(edge[0], edge[1], point) >= 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn point(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn both_diagonal_routes_stay_open_without_widening_the_entire_gap() {
        let button = rect(100, 200, 140, 240);
        let popup = rect(0, 80, 240, 180);
        for destination in [point(10, 170), point(229, 170)] {
            for step in 0..=100 {
                let current = point(
                    120 + (destination.x - 120) * step / 100,
                    220 + (destination.y - 220) * step / 100,
                );
                assert!(hover_contains(button, Some(popup), current), "{current:?}");
            }
        }
        assert!(hover_contains(button, Some(popup), point(60, 190)));
        assert!(hover_contains(button, Some(popup), point(180, 190)));
        for outside in [
            point(0, 199),
            point(239, 199),
            point(90, 240),
            point(140, 240),
        ] {
            assert!(!hover_contains(button, Some(popup), outside), "{outside:?}");
        }
    }

    #[test]
    fn negative_monitor_coordinates_and_top_or_side_taskbars_work() {
        let button = rect(-520, -60, -480, -20);
        let popup = rect(-720, -200, -280, -80);
        assert!(hover_contains(button, Some(popup), point(-600, -70)));
        assert!(hover_contains(button, Some(popup), point(-400, -70)));
        assert!(!hover_contains(button, Some(popup), point(-721, -70)));
        assert!(hover_contains(
            rect(100, 0, 140, 40),
            Some(rect(0, 60, 240, 160)),
            point(60, 50)
        ));
        assert!(hover_contains(
            rect(0, 100, 40, 140),
            Some(rect(60, 0, 160, 240)),
            point(50, 60)
        ));
    }

    #[test]
    fn rectangle_edges_remain_half_open_and_no_popup_adds_no_corridor() {
        let button = rect(100, 200, 140, 240);
        for inside in [point(100, 200), point(139, 239)] {
            assert!(hover_contains(button, None, inside));
        }
        for outside in [point(99, 200), point(140, 239), point(100, 240)] {
            assert!(!hover_contains(button, None, outside));
        }
        let popup = rect(0, 80, 240, 180);
        assert!(hover_contains(button, Some(popup), point(0, 80)));
        assert!(hover_contains(button, Some(popup), point(239, 179)));
        assert!(!hover_contains(button, Some(popup), point(240, 179)));
        assert!(!hover_contains(button, Some(popup), point(0, 79)));
    }

    #[test]
    fn overlapping_empty_and_single_pixel_rectangles_are_well_defined() {
        let button = rect(10, 10, 30, 30);
        assert!(hover_contains(
            button,
            Some(rect(20, 20, 40, 40)),
            point(30, 20)
        ));
        assert!(!hover_contains(
            button,
            Some(rect(20, 20, 40, 40)),
            point(39, 10)
        ));
        assert!(!hover_contains(button, Some(rect(0, 0, 0, 0)), point(1, 1)));
        assert!(hover_contains(
            rect(0, 0, 0, 0),
            Some(button),
            point(15, 15)
        ));
        let pixel = rect(3, 3, 4, 4);
        assert!(hover_contains(pixel, Some(pixel), point(3, 3)));
        assert!(!hover_contains(pixel, Some(pixel), point(4, 4)));
        assert!(hover_contains(pixel, Some(rect(8, 8, 9, 9)), point(5, 5)));
        assert!(!hover_contains(pixel, Some(rect(8, 8, 9, 9)), point(5, 6)));
    }

    #[test]
    fn cross_products_do_not_overflow_at_full_signed_coordinate_span() {
        let button = rect(i32::MIN, i32::MIN, i32::MIN + 20, i32::MIN + 20);
        let popup = rect(i32::MAX - 20, i32::MAX - 20, i32::MAX, i32::MAX);
        assert!(hover_contains(button, Some(popup), point(0, 0)));
        assert!(!hover_contains(
            button,
            Some(popup),
            point(i32::MIN, i32::MAX)
        ));
        assert!(!hover_contains(
            button,
            Some(popup),
            point(i32::MAX, i32::MAX)
        ));
    }
}
