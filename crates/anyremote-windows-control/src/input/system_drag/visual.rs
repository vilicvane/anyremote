//! Read-only attribution of a WinRT artwork window to an accepted press.
use super::{receiver::Receiver, witness, *};
use crate::window::OwnedHandle;
use windows::Win32::Foundation::{
    ERROR_CANNOT_FIND_WND_CLASS, ERROR_SUCCESS, GetLastError, SetLastError,
};
use windows::core::w;

/// The window containing native transparent drag artwork for one observed
/// press. The HWND is borrowed and revocable. Use it only as a capture source
/// and discard cached output when the observation ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragVisual {
    /// Current top-level artwork window.
    pub hwnd: HWND,
    /// Process of the witnessed system drag receiver.
    pub pid: u32,
    /// GUI thread that owns the artwork. It may differ from the capture thread.
    pub thread_id: u32,
}

const LIMIT: usize = 32;

// Hook-thread bookkeeping. A destroyed handle cannot acquire a new lifetime
// under the old press, even if the actor first queries it after reuse.
#[derive(Default)]
pub(super) struct Lifetime {
    retired: [usize; LIMIT],
    count: usize,
    bound: Option<usize>,
    ended: bool,
}

impl Lifetime {
    pub(super) fn closed(&mut self, hwnd: usize) {
        if self.bound == Some(hwnd) {
            self.ended = true;
        } else if self.bound.is_none() && !self.ended && !self.retired[..self.count].contains(&hwnd)
        {
            if self.count == LIMIT {
                self.ended = true;
            } else {
                self.retired[self.count] = hwnd;
                self.count += 1;
            }
        }
    }

    pub(super) fn admit(&mut self, hwnd: usize) -> bool {
        if hwnd == 0
            || self.bound.is_some_and(|previous| previous != hwnd)
            || self.retired[..self.count].contains(&hwnd)
        {
            self.ended = true;
        }
        if self.ended {
            return false;
        }
        self.bound = Some(hwnd);
        true
    }
}

pub(super) struct Observer {
    witness: witness::Witness,
    before: Vec<HWND>,
    receiver: Option<Receiver>,
    bound: Option<(DragVisual, OwnedHandle)>,
    ended: bool,
}

impl Observer {
    pub(super) fn arm(root: &TrackedWindow, thread: u32, epoch: u64) -> Option<Self> {
        let witness = witness::Witness::arm_visual(root.clone(), thread, epoch).ok()?;
        let mut before = Vec::new();
        windows(|hwnd| before.push(hwnd))?;
        Some(Self {
            witness,
            before,
            receiver: None,
            bound: None,
            ended: false,
        })
    }

    pub(super) fn committed(&mut self) {
        self.witness.committed();
    }

    pub(super) fn record_motion(&mut self, motion: super::transfer::Motion) {
        self.witness.record_motion(motion);
    }

    pub(super) fn current(
        &mut self,
        root: &TrackedWindow,
        thread: u32,
        epoch: u64,
    ) -> Option<DragVisual> {
        if self.ended {
            return None;
        }
        let result = self.observe(root, thread, epoch);
        if self.bound.is_some() && result.is_none() {
            self.ended = true;
        }
        result
    }

    fn observe(&mut self, root: &TrackedWindow, thread: u32, epoch: u64) -> Option<DragVisual> {
        // SAFETY: Read-only GUI state; no target is activated or sent input.
        let active = unsafe {
            GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 && GetForegroundWindow() == root.hwnd()
        };
        if !active {
            return None;
        }
        let source_capture = gui_info(thread).ok()?.hwndCapture;
        let foreground_capture = gui_info(0).ok()?.hwndCapture;
        let capture = if !source_capture.0.is_null() && source_capture == foreground_capture {
            source_capture
        } else if source_capture.0.is_null() && foreground_capture.0.is_null() {
            self.witness.detached_broker_capture()?
        } else {
            return None;
        };
        if self.receiver.is_none() {
            if !super::receiver::receiver_class(capture) {
                return None;
            }
            let origin = PointerOrigin::from_hit(root.clone(), root.hwnd()).ok()?;
            self.receiver = Some(Receiver::bind(&origin, capture).ok()?);
        }
        let receiver = self.receiver.as_ref()?;
        if receiver.hwnd() != capture {
            self.ended = true;
            return None;
        }
        let observation = self.witness.observe(epoch, capture).ok()?;
        match observation {
            witness::Observation::SourceCaptured | witness::Observation::InTarget => {}
            witness::Observation::Pending => return None,
            witness::Observation::Ended | witness::Observation::Invalid => {
                self.ended = true;
                return None;
            }
        }
        let mut candidates = Candidates::default();
        windows(|hwnd| {
            if let Some(id) = identity(hwnd, receiver.pid()) {
                candidates.add(id, &self.before);
            }
        })?;
        if candidates.ambiguous {
            self.ended = true;
            return None;
        }
        let id = candidates.only?;
        if self.bound.is_none() {
            self.bound = Some((id, receiver.visual_thread(id.thread_id).ok()?));
        }
        let (original, handle) = self.bound.as_ref()?;
        if *original != id {
            return None;
        }
        receiver.check_visual_thread(handle, id.thread_id).ok()?;
        receiver.validate().ok()?;
        if identity(id.hwnd, receiver.pid()) != Some(id)
            || !self.witness.admit_visual(id.hwnd.0 as usize)
        {
            return None;
        }
        Some(id)
    }
}

#[derive(Default)]
struct Candidates {
    only: Option<DragVisual>,
    ambiguous: bool,
}

impl Candidates {
    fn add(&mut self, id: DragVisual, before: &[HWND]) {
        self.ambiguous |= before.contains(&id.hwnd) || self.only.is_some();
        self.only = Some(id);
    }
}

// EnumWindows can omit this composited system window. Search the top-level
// class directly, including hidden windows for the pre-press inventory.
fn windows(mut visit: impl FnMut(HWND)) -> Option<()> {
    let mut after = None;
    for _ in 0..=LIMIT {
        // SAFETY: A class lookup reads handles on the calling desktop.
        // A normal end of search often leaves the error slot alone. An
        // invalid predecessor is an incomplete scan, not proof of uniqueness.
        unsafe { SetLastError(ERROR_SUCCESS) };
        // SAFETY: Only the predecessor and a static window class are supplied.
        let hwnd = match unsafe { FindWindowExW(None, after, w!("DragVisualWindow"), None) } {
            Ok(hwnd) => hwnd,
            Err(_) => {
                return matches!(
                    // SAFETY: Read this thread's error immediately after lookup.
                    unsafe { GetLastError() },
                    ERROR_SUCCESS | ERROR_CANNOT_FIND_WND_CLASS
                )
                .then_some(());
            }
        };
        if Some(hwnd) == after {
            return None;
        }
        visit(hwnd);
        after = Some(hwnd);
    }
    None
}

fn identity(hwnd: HWND, broker: u32) -> Option<DragVisual> {
    let mut pid = 0;
    let mut class = [0u16; 32];
    // SAFETY: Bounded class and process queries; handles may have expired.
    let (thread_id, len, visible_root) = unsafe {
        (
            GetWindowThreadProcessId(hwnd, Some(&mut pid)),
            GetClassNameW(hwnd, &mut class),
            IsWindowVisible(hwnd).as_bool() && GetAncestor(hwnd, GA_ROOT) == hwnd,
        )
    };
    (pid == broker
        && thread_id != 0
        && len > 0
        && class[..len as usize]
            .iter()
            .copied()
            .eq("DragVisualWindow".encode_utf16())
        && visible_root)
        .then_some(DragVisual {
            hwnd,
            pid,
            thread_id,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_new_visual_from_the_bound_broker_is_eligible() {
        let visual = |hwnd: usize| DragVisual {
            hwnd: HWND(hwnd as _),
            pid: 10,
            thread_id: 20,
        };
        let before = [visual(1).hwnd];
        let mut candidates = Candidates::default();
        candidates.add(visual(2), &before);
        assert!(!candidates.ambiguous);
        assert_eq!(candidates.only, Some(visual(2)));
        candidates.add(visual(3), &before);
        assert!(candidates.ambiguous);
        let mut stale = Candidates::default();
        stale.add(visual(1), &before);
        assert!(stale.ambiguous);
    }

    #[test]
    fn hidden_destroyed_and_reused_artwork_cannot_rebind() {
        let mut life = Lifetime::default();
        life.closed(1);
        assert!(life.admit(2));
        life.closed(7);
        assert!(life.admit(2));
        life.closed(2);
        assert!(!life.admit(2));
        assert!(!life.admit(3));
        let mut reused = Lifetime::default();
        reused.closed(7);
        assert!(!reused.admit(7));
    }

    #[test]
    fn replacement_and_lost_history_end_only_this_press() {
        let mut life = Lifetime::default();
        assert!(life.admit(1));
        assert!(!life.admit(2));
        assert!(!life.admit(1));
        let mut overflow = Lifetime::default();
        for id in 1..=LIMIT + 1 {
            overflow.closed(id);
        }
        assert!(!overflow.admit(LIMIT + 2));
        assert!(Lifetime::default().admit(1));
    }
}
