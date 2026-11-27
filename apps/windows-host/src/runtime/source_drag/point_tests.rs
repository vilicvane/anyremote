use super::anchored_client_point;
use anyremote_windows_control::{ClientPoint, Rect};

#[test]
fn original_image_motion_keeps_outside_intent_until_controller_routing() {
    let client = Rect {
        left: -200,
        top: -100,
        right: 100,
        bottom: 200,
    };
    for (point, expected) in [
        ([-1, 50], [-1, 50]),
        ([300, 50], [300, 50]),
        ([50, -1], [50, -1]),
        ([50, 300], [50, 300]),
        ([330, 340], [330, 340]),
    ] {
        let actual = anchored_client_point([-150, -50], point, [50, 50], client).unwrap();
        assert_eq!(
            actual,
            ClientPoint {
                x: expected[0],
                y: expected[1]
            }
        );
    }
}

#[test]
fn moved_root_rebases_client_coordinates_without_changing_physical_intent() {
    let current = Rect {
        left: -180,
        top: -70,
        right: 120,
        bottom: 230,
    };
    let actual = anchored_client_point([-150, -50], [330, 340], [50, 50], current).unwrap();
    assert_eq!(actual, ClientPoint { x: 310, y: 310 });
    assert_eq!(
        [current.left + actual.x, current.top + actual.y],
        [130, 240]
    );
    assert!(anchored_client_point([i32::MAX, 0], [i32::MAX, 0], [-1, 0], current).is_err());
}
