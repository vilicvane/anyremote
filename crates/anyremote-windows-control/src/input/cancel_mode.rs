//! Native message completion, independent of callback timing and controller lifetime.
use super::capture::PointerOrigin;
use crate::Error;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{SendMessageCallbackW, WM_CANCELMODE},
};

static NEXT_COOKIE: AtomicUsize = AtomicUsize::new(1);

fn callbacks() -> &'static Mutex<HashMap<usize, Weak<Completion>>> {
    static CALLBACKS: OnceLock<Mutex<HashMap<usize, Weak<Completion>>>> = OnceLock::new();
    CALLBACKS.get_or_init(Mutex::default)
}

struct Completion {
    cookie: usize,
    origin: PointerOrigin,
    completed: AtomicBool,
}

impl Drop for Completion {
    fn drop(&mut self) {
        // No strong registry reference: even a message that never completes
        // stops occupying an entry when its last owning gesture is discarded.
        callbacks()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.cookie);
    }
}

/// Retained across controller retirement while the native gesture is quarantined.
#[derive(Clone)]
pub(super) struct ModeRequest(Arc<Completion>);

impl ModeRequest {
    /// The caller must validate the exact source/capture lease immediately before
    /// calling. Success means admission, not that WM_CANCELMODE has returned.
    /// A cross-thread completion requires the sending thread to pump messages.
    pub(super) fn send(origin: &PointerOrigin, hwnd: HWND) -> Result<Self, Error> {
        #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
        let cookie = NEXT_COOKIE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| Error::ObservationLost)?;
        let request = Self(Arc::new(Completion {
            cookie,
            origin: origin.clone(),
            completed: AtomicBool::new(false),
        }));
        callbacks()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(cookie, Arc::downgrade(&request.0));
        // SAFETY: The caller just validated this destination; the fixed message
        // has no pointer payload. The cookie is never a memory address or reused.
        // No registry lock is held: same-thread completion may run synchronously.
        unsafe {
            SendMessageCallbackW(
                hwnd,
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
                Some(completed),
                cookie,
            )
        }
        .map_err(|error| Error::native("send capture cancellation callback", error))?;
        Ok(request)
    }

    pub(super) fn completed(&self) -> bool {
        self.0.completed.load(Ordering::Acquire)
    }
}

unsafe extern "system" fn completed(_hwnd: HWND, _message: u32, cookie: usize, _result: LRESULT) {
    let completion = {
        let callbacks = callbacks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        callbacks.get(&cookie).and_then(Weak::upgrade)
    };
    // A late callback after final drop is harmless. Release the registry lock
    // before dropping the upgraded Arc or waking the tracker's own mutex/event.
    if let Some(completion) = completion {
        completion.completed.store(true, Ordering::Release);
        completion.origin.wake_cleanup();
    }
}

#[cfg(test)]
mod tests;
