//! Confirms an otherwise ambiguous START using a source-thread subscription
//! installed after the native DOWN returned successfully. The ordinary hook
//! continues collecting competing starts, capture, and termination events.
use super::{Armed, Event, Registry};
use std::sync::{Weak, atomic::Ordering};
use windows::Win32::UI::{
    Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent, WINEVENTPROC},
    WindowsAndMessaging::{EVENT_OBJECT_DRAGSTART, WINEVENT_OUTOFCONTEXT},
};

#[derive(Default)]
pub(crate) struct Subscription {
    owner: Weak<Armed>,
    hook: Option<HWINEVENTHOOK>,
    last_boundary: Option<u32>,
}

impl Subscription {
    pub(crate) fn refresh(&mut self, registry: &Registry, callback: WINEVENTPROC) {
        let current = registry.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if self.owner.ptr_eq(&current) {
            return;
        }
        self.close();
        let Some(armed) = current.upgrade() else {
            return;
        };
        let Some(&tick) = armed.submitted.get() else {
            return;
        };
        // Keep a late callback from an old, recycled native hook from certifying
        // a second press on this same boundary tick.
        if self.last_boundary == Some(tick) {
            return;
        }
        self.last_boundary = Some(tick);
        self.owner = current;
        // SAFETY: Registration and removal both run on the observer's message
        // thread. Native events from before installation are not replayed.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_DRAGSTART,
                EVENT_OBJECT_DRAGSTART,
                None,
                callback,
                0,
                armed.thread,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if !hook.0.is_null() {
            armed.start_hook.store(hook.0 as usize, Ordering::Release);
            self.hook = Some(hook);
        }
    }

    fn close(&mut self) {
        if let Some(hook) = self.hook.take() {
            if let Some(armed) = self.owner.upgrade() {
                armed.start_hook.store(0, Ordering::Release);
            }
            // SAFETY: This subscription is retained on its registering thread.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
        self.owner = Weak::new();
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.close();
    }
}

impl Registry {
    pub(crate) fn confirm_start(&self, hook: HWINEVENTHOOK, event: Event) -> bool {
        let Some(armed) = self.0.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else {
            return false;
        };
        if hook.0.is_null()
            || armed.start_hook.load(Ordering::Acquire) != hook.0 as usize
            || event.kind != EVENT_OBJECT_DRAGSTART
            || event.thread != armed.thread
            || armed.submitted.get() != Some(&event.time)
        {
            return false;
        }
        let mut inbox = armed.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if inbox.confirmed_start.replace(event).is_some() {
            inbox.overflow = true;
        }
        armed.arrived.notify_one();
        true
    }
}
