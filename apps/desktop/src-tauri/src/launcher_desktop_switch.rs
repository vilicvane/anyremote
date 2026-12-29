//! Explorer can handle the entire arrow press without delivering a WM_KEYDOWN
//! to the focused window. Correlate its physical chord with this surface's
//! still-pending modifiers, even when the GUI thread processes them later.
use std::{collections::VecDeque, sync::Mutex};
use windows::Win32::Foundation::HWND;

static SURFACES: Mutex<Vec<Surface>> = Mutex::new(Vec::new());

struct Surface {
    root: isize,
    child: isize,
    chords: Chords,
}

#[derive(Default)]
struct Chords {
    recent: VecDeque<(u32, u8)>,
    // Under a stalled GUI, keep bare prefixes local when an older observation
    // has been evicted. Ordinary commands still flush their own modifiers.
    evicted: [Option<u32>; 4],
}

const MAX_CHORDS: usize = 32;

impl Chords {
    fn record(&mut self, time: u32, mask: u8) {
        if self.recent.back() == Some(&(time, mask)) {
            return;
        }
        if self.recent.len() == MAX_CHORDS
            && let Some((old, sides)) = self.recent.pop_front()
        {
            for (index, watermark) in self.evicted.iter_mut().enumerate() {
                if sides & (1 << index) != 0 {
                    *watermark = Some(old);
                }
            }
        }
        self.recent.push_back((time, mask));
    }

    fn claimed(&self, bit: u8, from: u32, until: u32) -> bool {
        let elapsed = until.wrapping_sub(from);
        self.recent
            .iter()
            .any(|&(time, sides)| sides & bit != 0 && time.wrapping_sub(from) <= elapsed)
            || self.evicted[bit.trailing_zeros() as usize]
                .is_some_and(|time| time.wrapping_sub(from) as i32 >= 0)
    }
}

/// A native presenter can reuse its video surface when changing view modes.
/// Return whether the caller should discard the previous mode's key prefix.
pub(super) fn bind(root: HWND, child: HWND, desktop: bool) -> bool {
    let mut registered = SURFACES.lock().unwrap();
    let existing = registered.iter().position(|s| s.child == child.0 as isize);
    if let Some(index) = existing {
        if desktop {
            return false;
        }
        registered.swap_remove(index);
        true
    } else if desktop {
        registered.push(Surface {
            root: root.0 as isize,
            child: child.0 as isize,
            chords: Chords::default(),
        });
        true
    } else {
        false
    }
}

pub(super) fn reset(child: HWND, destroy: bool) {
    let mut registered = SURFACES.lock().unwrap();
    if destroy {
        registered.retain(|s| s.child != child.0 as isize);
    } else if let Some(s) = registered.iter_mut().find(|s| s.child == child.0 as isize) {
        s.chords = Chords::default();
    }
}

pub(super) fn observe(root: HWND, time: u32, sides: [bool; 4]) {
    let mut registered = SURFACES.lock().unwrap();
    if let Some(s) = registered.iter_mut().find(|s| s.root == root.0 as isize) {
        let mask = sides
            .iter()
            .enumerate()
            .fold(0, |m, (i, &down)| m | (u8::from(down) << i));
        s.chords.record(time, mask);
    }
}

pub(super) fn claimed(child: HWND, bit: u8, from: u32, until: u32) -> bool {
    SURFACES
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.child == child.0 as isize)
        .is_some_and(|s| s.chords.claimed(bit, from, until))
}

/// Returns the video surface child HWND if `foreground` is a live Full Desktop
/// viewer root or its child video surface.
pub(super) fn active_desktop_surface(foreground: HWND) -> Option<HWND> {
    if foreground.0.is_null() {
        return None;
    }
    let fg = foreground.0 as isize;
    SURFACES
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.root == fg || s.child == fg)
        .map(|s| HWND(s.child as *mut _))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_matching_side_and_press_interval_claim_the_pending_prefix() {
        let mut chords = Chords::default();
        chords.record(u32::MAX - 2, 1 | 8);
        assert!(chords.claimed(1, u32::MAX - 8, 4));
        assert!(chords.claimed(8, u32::MAX - 2, 0));
        assert!(!chords.claimed(4, u32::MAX - 8, 4));
        assert!(!chords.claimed(1, u32::MAX - 10, u32::MAX - 3));
        assert!(!chords.claimed(1, 1, 12));
    }

    #[test]
    fn desktop_observations_follow_only_the_registered_window_and_its_focus_lifetime() {
        let root = HWND(0x601usize as _);
        let surface = HWND(0x602usize as _);
        let other = HWND(0x603usize as _);
        assert!(bind(root, surface, true));
        assert!(!bind(root, surface, true));
        observe(other, 101, [true, false, true, false]);
        assert!(!claimed(surface, 1, 100, 102));
        observe(root, 102, [false, true, true, false]);
        assert!(claimed(surface, 4, 100, 102));
        assert!(!claimed(other, 4, 100, 102));
        reset(surface, false);
        assert!(!claimed(surface, 4, 100, 102));
        assert!(bind(root, surface, false));
        observe(root, 104, [true, false, false, true]);
        assert!(!claimed(surface, 8, 100, 105));
        assert!(bind(root, surface, true));
        reset(surface, true);
        assert!(!bind(root, surface, false));
    }
}
