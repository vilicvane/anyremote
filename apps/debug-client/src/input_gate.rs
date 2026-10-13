use anyremote_session::Geometry;

/// Whether an image pixel belongs to the captured window's native client area.
/// Captures can contain title bars, resize borders, or only part of the client.
/// This gate is for positioning/presses; an owned button UP must not be dropped
/// merely because its pointer moved outside this rectangle.
pub(crate) fn in_client(point: [i32; 2], size: [u32; 2], geometry: &Geometry) -> bool {
    (0..2).all(|axis| {
        if point[axis] < 0 || point[axis] as u32 >= size[axis] {
            return false;
        }
        let screen = i64::from(geometry.capture_origin[axis]) + i64::from(point[axis]);
        screen >= i64::from(geometry.client[axis]) && screen < i64::from(geometry.client[axis + 2])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(origin: [i32; 2], client: [i32; 4]) -> Geometry {
        Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 1, 1],
            client,
            capture_origin: origin,
        }
    }

    #[test]
    fn live_capture_title_and_borders_are_not_client_input() {
        let geometry = geometry([51, 80], [53, 138, 367, 347]);
        let size = [318, 269];
        assert!(in_client([2, 58], size, &geometry));
        assert!(in_client([315, 266], size, &geometry));
        assert!(!in_client([100, 20], size, &geometry));
        assert!(!in_client([1, 100], size, &geometry));
        assert!(!in_client([316, 100], size, &geometry));
        assert!(!in_client([100, 267], size, &geometry));
    }

    #[test]
    fn negative_monitor_coordinates_and_clipped_capture_stay_physical() {
        let geometry = geometry([-1920, -200], [-1912, -170, -1500, 300]);
        assert!(in_client([8, 30], [300, 300], &geometry));
        assert!(in_client([299, 299], [300, 300], &geometry));
        assert!(!in_client([300, 299], [300, 300], &geometry));
        assert!(!in_client([-1, 30], [300, 300], &geometry));
        assert!(!in_client([8, 29], [300, 300], &geometry));
    }

    #[test]
    fn invalid_or_overflowing_geometry_never_wraps_into_the_client() {
        let overflowing = geometry([i32::MAX, i32::MIN], [0, 0, 100, 100]);
        assert!(!in_client([100, 100], [200, 200], &overflowing));
        let empty = geometry([0, 0], [20, 20, 20, 30]);
        assert!(!in_client([20, 25], [100, 100], &empty));
        let normal = geometry([0, 0], [0, 0, 100, 100]);
        assert!(!in_client([0, 0], [0, 100], &normal));
    }
}
