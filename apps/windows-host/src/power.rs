//! Scoped Windows power requests for active remote sessions.
//!
//! While a remote client is connected (in either `ExclusiveVirtual` loopback
//! RDP or `DirectDesktop` mode), the physical console may receive no local HID
//! activity. When `VIDEOIDLE` expires (commonly 5 minutes on AC), powering off
//! the physical display triggers a WDDM D0->D3 transition while WGC + D3D11 +
//! hardware H.264 MFT are actively running on the GPU, which can stall
//! `dxgkrnl` (`LKD_0x193_DxgkrnlLiveDump:81E`) and drop the remote session.
//!
//! Holding a kernel `PowerCreateRequest` (`PowerRequestSystemRequired` +
//! `PowerRequestDisplayRequired`) strictly for the lifetime of an active
//! remote session keeps the GPU and display pipeline awake while remote work is
//! in progress, and releases immediately on disconnect / standby / local
//! takeover so normal idle screen-off and sleep resume automatically.

use anyhow::{Context, Result};
use std::os::windows::ffi::OsStrExt;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Power::{
                POWER_REQUEST_TYPE, PowerClearRequest, PowerCreateRequest,
                PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest,
            },
            SystemServices::POWER_REQUEST_CONTEXT_VERSION,
            Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0},
        },
    },
    core::PWSTR,
};

/// RAII kernel power-request guard keeping system and display awake while a
/// remote session is active. Dropping clears every acquired request and closes
/// the kernel handle.
pub(crate) struct ActiveSessionPowerGuard {
    handle: HANDLE,
    system_held: bool,
    display_held: bool,
}

// SAFETY: Win32 kernel power-request handles have no thread affinity and
// `PowerClearRequest` / `CloseHandle` are thread-safe kernel operations.
unsafe impl Send for ActiveSessionPowerGuard {}
// SAFETY: Shared references perform no unsynchronized interior mutation.
unsafe impl Sync for ActiveSessionPowerGuard {}

impl ActiveSessionPowerGuard {
    pub(crate) fn acquire(reason: &str) -> Result<Self> {
        let mut wide: Vec<u16> = std::ffi::OsStr::new(reason)
            .encode_wide()
            .chain(Some(0))
            .collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(wide.as_mut_ptr()),
            },
        };

        // SAFETY: `wide` is NUL-terminated and remains live across `PowerCreateRequest`.
        let handle = unsafe { PowerCreateRequest(&context) }.context("PowerCreateRequest")?;
        let mut guard = Self {
            handle,
            system_held: false,
            display_held: false,
        };

        guard.set(PowerRequestSystemRequired, |g| &mut g.system_held)?;
        guard.set(PowerRequestDisplayRequired, |g| &mut g.display_held)?;
        Ok(guard)
    }

    fn set(
        &mut self,
        request_type: POWER_REQUEST_TYPE,
        slot: impl FnOnce(&mut Self) -> &mut bool,
    ) -> Result<()> {
        // SAFETY: `self.handle` is a live kernel power-request handle owned by `self`.
        unsafe { PowerSetRequest(self.handle, request_type) }
            .with_context(|| format!("PowerSetRequest({request_type:?})"))?;
        *slot(self) = true;
        Ok(())
    }
}

impl Drop for ActiveSessionPowerGuard {
    fn drop(&mut self) {
        // SAFETY: clears only the requests actually set on this owned kernel handle
        // before closing it once.
        unsafe {
            if self.display_held {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
                self.display_held = false;
            }
            if self.system_held {
                let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
                self.system_held = false;
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_guard_acquires_and_releases_cleanly() {
        let guard = ActiveSessionPowerGuard::acquire("AnyRemote power guard unit test").unwrap();
        assert!(guard.system_held);
        assert!(guard.display_held);
        drop(guard);
    }
}
