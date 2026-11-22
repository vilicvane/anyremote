//! Invalidation hints for explicitly registered catalog roots. No asset payload
//! or authorization is inferred from WinEvent, including an HWND reuse/spoof.

use anyhow::{Result, ensure};
use anyremote_windows_control::TrackedWindow;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};
use windows::Win32::{
    Foundation::HWND,
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{EVENT_OBJECT_VALUECHANGE, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT},
    },
};

const MAX_ROOTS: usize = 4096;

struct Entry {
    id: u64,
    dirty: bool,
}
struct State {
    hook: usize,
    roots: HashMap<usize, Entry>,
}

thread_local! {
    static OBSERVER: RefCell<Weak<RefCell<State>>> = const { RefCell::new(Weak::new()) };
}

/// Install and use on the existing actor message thread. Rc prevents transfer
/// to another thread; the actor's QS_ALLINPUT wait/pump delivers the callback.
pub(super) struct Changes {
    state: Rc<RefCell<State>>,
    hook: HWINEVENTHOOK,
}

impl Changes {
    pub(super) fn new() -> Result<Self> {
        ensure!(
            OBSERVER.with(|observer| observer.borrow().upgrade().is_none()),
            "catalog asset observer already installed on this thread"
        );
        let state = Rc::new(RefCell::new(State {
            hook: 0,
            roots: HashMap::new(),
        }));
        // SAFETY: the static callback is delivered on the installing thread.
        // No injected hook or arbitrary APP code executes on the actor.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_VALUECHANGE,
                EVENT_OBJECT_VALUECHANGE,
                None,
                Some(changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        ensure!(
            !hook.0.is_null(),
            "install catalog asset observer: {}",
            windows::core::Error::from_thread()
        );
        state.borrow_mut().hook = hook.0 as usize;
        OBSERVER.with(|observer| *observer.borrow_mut() = Rc::downgrade(&state));
        Ok(Self { state, hook })
    }

    /// Caller supplies only its already-authorized Independent directory roots.
    /// Replacing the registry retains coalesced hints only for unchanged strong
    /// lifetimes. Any failure clears the old registration, never preserves an
    /// earlier grant. No TrackedWindow authority is created by the callback.
    pub(super) fn replace<'a>(
        &mut self,
        roots: impl IntoIterator<Item = &'a TrackedWindow>,
    ) -> Result<()> {
        let mut old = std::mem::take(&mut self.state.borrow_mut().roots);
        let mut next = HashMap::new();
        for target in roots {
            ensure!(
                next.len() < MAX_ROOTS,
                "catalog asset observer root limit exceeded"
            );
            target.validate()?;
            let hwnd = target.hwnd().0 as usize;
            let id = target.id().value();
            let dirty = old
                .remove(&hwnd)
                .is_some_and(|entry| entry.id == id && entry.dirty);
            ensure!(
                next.insert(hwnd, Entry { id, dirty }).is_none(),
                "duplicate catalog asset root"
            );
        }
        self.state.borrow_mut().roots = next;
        Ok(())
    }

    /// Drain after the actor pumps messages. IDs request a fresh, strongly
    /// validated read; they are never themselves a returned progress value.
    pub(super) fn drain(&mut self) -> Vec<u64> {
        let mut state = self.state.borrow_mut();
        let mut ids: Vec<_> = state
            .roots
            .values_mut()
            .filter_map(|entry| std::mem::take(&mut entry.dirty).then_some(entry.id))
            .collect();
        ids.sort_unstable();
        ids
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        // SAFETY: same thread and exact owned hook; Rc prevents other owners.
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
        OBSERVER.with(|observer| *observer.borrow_mut() = Weak::new());
    }
}

unsafe extern "system" fn changed(
    hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if event != EVENT_OBJECT_VALUECHANGE
        || object != OBJID_WINDOW.0
        || child != 0
        || hwnd.0.is_null()
    {
        return;
    }
    let state = OBSERVER.with(|observer| observer.borrow().upgrade());
    let Some(state) = state else {
        return;
    };
    let mut state = state.borrow_mut();
    if state.hook != hook.0 as usize {
        return;
    }
    if let Some(entry) = state.roots.get_mut(&(hwnd.0 as usize)) {
        // One fixed bit per authorized root. No queue growth, allocation,
        // native query, desktop enumeration, or asset read in the callback.
        entry.dirty = true;
    }
}

#[cfg(test)]
#[path = "catalog_asset_changes_tests.rs"]
mod tests;
