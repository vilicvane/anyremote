//! A final translation is accepted only at the endpoint of an applied MOVE.
//! This does not infer resizing, snapping or a system drag/drop destination.
use super::*;
use anyremote_windows_control::{ClientPoint, Rect};

#[cfg_attr(test, derive(Clone))]
pub(super) struct Submitted {
    sample: WindowSnapshot,
    point: [i32; 2],
}

impl Submitted {
    pub(super) fn applied(
        sample: &WindowSnapshot,
        point: ClientPoint,
        exact: bool,
    ) -> Option<Self> {
        // Successful input required this same geometry. Only an original point
        // inside the client needs no routing-dependent clamping; the public
        // result does not report which fallback point was chosen outside it.
        // The exact variant promises the unmodified point, including outside.
        let x = i32::try_from(i64::from(sample.client.left) + i64::from(point.x)).ok()?;
        let y = i32::try_from(i64::from(sample.client.top) + i64::from(point.y)).ok()?;
        if !exact && !sample.client.contains(x, y) {
            return None;
        }
        Some(Self {
            sample: sample.clone(),
            point: [x, y],
        })
    }

    pub(super) fn position_aba(&self, current: &WindowSnapshot) -> bool {
        same_frame(&self.sample, current)
            && self.sample.window == current.window
            && self.sample.position_revision != current.position_revision
    }
}

pub(super) struct TerminalTranslation {
    goal: Rect,
    previous: WindowSnapshot,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Waiting,
    Arrived,
    Rejected,
}

fn same_frame(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.layout_matches(b)
        && a.hwnd == b.hwnd
        && a.pid == b.pid
        && a.thread_id == b.thread_id
        && a.owner == b.owner
        && b.foreground
        && b.visible
        && b.enabled
        && !b.minimized
        && !b.maximized
}

fn toward(from: i32, current: i32, goal: i32) -> bool {
    (from.min(goal)..=from.max(goal)).contains(&current)
}

impl TerminalTranslation {
    /// The caller has independently proved the original root's native loop
    /// and root capture while the synchronized original LEFT is still owned.
    pub(super) fn new(
        press: &Press,
        submitted: &Submitted,
        current: &WindowSnapshot,
    ) -> Option<Self> {
        if !same_frame(&press.original, &submitted.sample)
            || !same_frame(&submitted.sample, current)
        {
            return None;
        }
        let delta = [
            i64::from(submitted.point[0]) - i64::from(press.anchor[0]),
            i64::from(submitted.point[1]) - i64::from(press.anchor[1]),
        ];
        let old = press.original.window;
        let goal = Rect {
            left: i32::try_from(i64::from(old.left) + delta[0]).ok()?,
            top: i32::try_from(i64::from(old.top) + delta[1]).ok()?,
            right: i32::try_from(i64::from(old.right) + delta[0]).ok()?,
            bottom: i32::try_from(i64::from(old.bottom) + delta[1]).ok()?,
        };
        if goal == press.original.window && press.motion == Motion::Undecided {
            return None;
        }
        let mut candidate = Self {
            goal,
            previous: submitted.sample.clone(),
        };
        (candidate.observe(current) != Progress::Rejected).then_some(candidate)
    }

    pub(super) fn observe(&mut self, current: &WindowSnapshot) -> Progress {
        let previous = &self.previous;
        if !same_frame(previous, current)
            || current.input_revision < previous.input_revision
            || !toward(previous.window.left, current.window.left, self.goal.left)
            || !toward(previous.window.top, current.window.top, self.goal.top)
            || if current.window == previous.window {
                current.position_revision != previous.position_revision
            } else {
                current.position_revision <= previous.position_revision
            }
        {
            return Progress::Rejected;
        }
        self.previous = current.clone();
        if current.window == self.goal {
            Progress::Arrived
        } else {
            Progress::Waiting
        }
    }
}
