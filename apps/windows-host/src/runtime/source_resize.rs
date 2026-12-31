//! Evidence used while the exact root owns a native move/size loop.
use anyremote_windows_control::{Rect, WindowSnapshot};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) enum Motion {
    #[default]
    Undecided,
    Translating,
    Resizing(Edges),
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Edges {
    horizontal: Fixed,
    vertical: Fixed,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Fixed {
    #[default]
    Undetermined,
    Start,
    End,
}

impl Fixed {
    fn observe(self, start: (i32, i32), end: (i32, i32)) -> Option<Self> {
        let side = match (start.0 == start.1, end.0 == end.1) {
            (true, true) => return Some(self),
            (true, false) => Self::Start,
            (false, true) => Self::End,
            (false, false) => return None,
        };
        (self == Self::Undetermined || self == side).then_some(side)
    }
}

impl Edges {
    /// Windows can snap to APP size increments. Compare measured rectangles,
    /// retaining the fixed side of each axis even on a return to the DOWN size.
    fn observe(self, old: Rect, new: Rect) -> Option<Self> {
        if new.left >= new.right || new.top >= new.bottom {
            return None;
        }
        Some(Self {
            horizontal: self
                .horizontal
                .observe((old.left, new.left), (old.right, new.right))?,
            vertical: self
                .vertical
                .observe((old.top, new.top), (old.bottom, new.bottom))?,
        })
    }
}

fn insets(window: Rect, client: Rect) -> [i64; 4] {
    [
        i64::from(client.left) - i64::from(window.left),
        i64::from(client.top) - i64::from(window.top),
        i64::from(window.right) - i64::from(client.right),
        i64::from(window.bottom) - i64::from(client.bottom),
    ]
}

pub(super) fn same_frame(original: &WindowSnapshot, sample: &WindowSnapshot) -> bool {
    !original.maximized && !sample.maximized && same_content_frame(original, sample)
}

pub(super) fn same_content_frame(original: &WindowSnapshot, sample: &WindowSnapshot) -> bool {
    let original_content = crate::window_frame::root_content_rect(original);
    let sample_content = crate::window_frame::root_content_rect(sample);
    original.maximized == sample.maximized
        && original.id == sample.id
        && original.owner == sample.owner
        && original.dpi == sample.dpi
        && sample.foreground
        && sample.visible
        && sample.enabled
        && !sample.minimized
        && sample_content.width() > 0
        && sample_content.height() > 0
        && insets(original.window, original_content) == insets(sample.window, sample_content)
}

/// Geometry evidence for a press which entered its root's native loop before
/// moving an edge. The caller must separately prove the same held press, native
/// move/size loop and capture on this exact root; this grants no input by itself.
pub(super) fn capture_keeps_mapping(
    original: &WindowSnapshot,
    earlier: &WindowSnapshot,
    current: &WindowSnapshot,
) -> bool {
    let unchanged = |sample: &WindowSnapshot| {
        same_frame(original, sample)
            && sample.hwnd == original.hwnd
            && sample.pid == original.pid
            && sample.thread_id == original.thread_id
            && sample.window == original.window
            && sample.client == original.client
            && sample.position_revision == original.position_revision
            && sample.layout_revision == original.layout_revision
    };
    unchanged(original)
        && unchanged(earlier)
        && unchanged(current)
        && original.input_revision <= earlier.input_revision
        && earlier.input_revision <= current.input_revision
}

/// True when both opposite edges of at least one axis shifted in the same
/// direction (or the top-left returned to the starting origin after moving)
/// while width/height changed by at most minor DPI rounding (`<= 16px`).
/// Anchored border and corner resizes always return `false`.
pub(super) fn is_dpi_rounded_translation(before: Rect, after: Rect) -> bool {
    const MAX_ROUNDING_DELTA: u32 = 16;
    let dl = i64::from(after.left) - i64::from(before.left);
    let dr = i64::from(after.right) - i64::from(before.right);
    let dt = i64::from(after.top) - i64::from(before.top);
    let db = i64::from(after.bottom) - i64::from(before.bottom);
    let x_shifted = (dl > 0 && dr > 0) || (dl < 0 && dr < 0);
    let y_shifted = (dt > 0 && db > 0) || (dt < 0 && db < 0);
    let returned_to_origin = dl == 0 && dt == 0;
    (x_shifted || y_shifted || returned_to_origin)
        && after.width().abs_diff(before.width()) <= MAX_ROUNDING_DELTA
        && after.height().abs_diff(before.height()) <= MAX_ROUNDING_DELTA
}

impl Motion {
    /// Called only for a validated root currently in its own system loop.
    pub(super) fn observe(
        self,
        original: &WindowSnapshot,
        current: &WindowSnapshot,
        allow_resize: bool,
    ) -> Option<Self> {
        if !same_frame(original, current) {
            return None;
        }
        if (original.layout_matches(current)
            || (current.position_revision != original.position_revision
                && is_dpi_rounded_translation(original.window, current.window)))
            && !matches!(self, Self::Resizing(_))
        {
            return Some(if original.window != current.window {
                Self::Translating
            } else {
                self
            });
        }
        if !allow_resize || self == Self::Translating {
            return None;
        }
        let edges = match self {
            Self::Resizing(edges) => edges,
            _ => Edges::default(),
        };
        let edges = edges.observe(original.window, current.window)?;
        (edges != Edges::default()).then_some(Self::Resizing(edges))
    }

    /// A MOVE can refer to a still-presented frame from earlier in this press.
    /// Only the proven transform can bridge that frame to the live window.
    pub(super) fn admits(
        self,
        original: &WindowSnapshot,
        earlier: &WindowSnapshot,
        current: &WindowSnapshot,
    ) -> bool {
        match self {
            Self::Translating => {
                (earlier.layout_matches(current)
                    || is_dpi_rounded_translation(earlier.window, current.window))
                    && earlier.position_revision != current.position_revision
                    && earlier.window != current.window
            }
            Self::Resizing(edges) => {
                same_frame(original, earlier)
                    && (original.layout_revision..=current.layout_revision)
                        .contains(&earlier.layout_revision)
                    && edges.observe(original.window, earlier.window) == Some(edges)
                    && (earlier.layout_revision != current.layout_revision
                        || earlier.window != current.window)
            }
            Self::Undecided => false,
        }
    }
}
