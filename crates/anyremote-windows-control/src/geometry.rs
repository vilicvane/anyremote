//! Physical screen geometry, independent of a caller's DPI awareness.

/// A half-open rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    /// Inclusive left edge; negative monitor coordinates are valid.
    pub left: i32,
    /// Inclusive top edge; negative monitor coordinates are valid.
    pub top: i32,
    /// Exclusive right edge.
    pub right: i32,
    /// Exclusive bottom edge.
    pub bottom: i32,
}

impl Rect {
    /// Width in pixels, or zero for an empty or inverted rectangle.
    pub fn width(self) -> u32 {
        (i64::from(self.right) - i64::from(self.left)).max(0) as u32
    }

    /// Height in pixels, or zero for an empty or inverted rectangle.
    pub fn height(self) -> u32 {
        (i64::from(self.bottom) - i64::from(self.top)).max(0) as u32
    }

    /// Whether a physical screen position is inside this half-open rectangle.
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

impl From<windows::Win32::Foundation::RECT> for Rect {
    fn from(value: windows::Win32::Foundation::RECT) -> Self {
        Self {
            left: value.left,
            top: value.top,
            right: value.right,
            bottom: value.bottom,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Rect;

    #[test]
    fn signed_virtual_screen_coordinates_and_half_open_edges() {
        let rect = Rect {
            left: -1920,
            top: -400,
            right: 0,
            bottom: 680,
        };
        assert_eq!((rect.width(), rect.height()), (1920, 1080));
        assert!(rect.contains(-1920, -400));
        assert!(!rect.contains(0, 0));
        assert!(!rect.contains(-1, 680));
    }

    #[test]
    fn differences_do_not_overflow_signed_coordinates() {
        let rect = Rect {
            left: i32::MIN,
            right: i32::MAX,
            top: 1,
            bottom: 0,
        };
        assert_eq!(rect.width(), u32::MAX);
        assert_eq!(rect.height(), 0);
    }
}
