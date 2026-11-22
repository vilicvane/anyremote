//! Metadata-only observation of the documented dynamic WebAuthN channel name.
//! Every request still returns E_NOTIMPL. This is not a channel implementation,
//! source application attribution, readiness assertion, or authority grant.
//!
//! Microsoft documents `szEndpointName` as a NUL-terminated input string:
//! <https://learn.microsoft.com/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-createvirtualchannel>.
//! The exact channel name is MS-RDPEWA section 2.1 (Transport):
//! <https://learn.microsoft.com/openspecs/windows_protocols/ms-rdpewa/208970f6-5bea-4124-8ec0-38f0c317d9b1>.
use super::Event;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::WaitForSingleObject,
    },
    core::{BOOL, PCSTR, Result},
};

const ENDPOINT: &[u8] = b"WebAuthN_Channel\0";
pub(super) const CALLBACK: &str = "Connection.WebAuthNChannel.RequestObserved.MetadataV1";

/// Existing log `value` field, versioned by the fixed callback name:
/// bits 0..1 = internal LogonNotify-confirmed manual event;
/// bits 2..3 = internal Close-confirmed manual event;
/// bits 4..5 = coordinator Revoke event;
/// bits 6..7 = retained controller process exit;
/// bit 8 = existing callback session still equals this run's target session.
/// Each two-bit observation is 0=unsignaled, 1=signaled, 2=unknown.
/// Unsignaled Close does not prove Close was never entered: writing its durable
/// receipt can fail before the existing event is signaled. These sequential
/// native observations are metadata, never a transaction or admission decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Snapshot(u16);

impl Snapshot {
    pub(super) fn read(
        logon: &Event,
        closed: &Event,
        revoke: &Event,
        controller: &Event,
        session: &AtomicU32,
        target: u32,
    ) -> Self {
        let handles = [logon, closed, revoke, controller];
        let mut value = 0;
        for (index, event) in handles.into_iter().enumerate() {
            // SAFETY: callbacks retain these manual-reset events/process handle
            // throughout the query. Zero-time waits neither signal nor reset
            // these object types, and perform no WTS or user-token operation.
            let state = observed(unsafe { WaitForSingleObject(event.0, 0) });
            value |= state << (index * 2);
        }
        value |= u16::from(session.load(Ordering::Acquire) == target) << 8;
        Self(value)
    }

    pub(super) fn bits(self) -> u16 {
        self.0
    }
}

fn observed(wait: WAIT_EVENT) -> u16 {
    match wait {
        WAIT_TIMEOUT => 0,
        WAIT_OBJECT_0 => 1,
        _ => 2,
    }
}

/// # Safety
/// A non-null dynamic endpoint must satisfy the documented COM contract: a
/// readable NUL-terminated string for the duration of the call. This does not
/// make an arbitrary invalid non-null pointer safe. Static and null requests
/// are rejected without dereferencing the pointer.
pub(super) unsafe fn reject(
    endpoint: PCSTR,
    is_static: BOOL,
    observe: impl FnOnce() -> Snapshot,
    record: impl FnOnce(Snapshot),
) -> Result<usize> {
    if !is_static.as_bool() && !endpoint.is_null() {
        let mut exact = true;
        for (index, expected) in ENDPOINT.iter().enumerate() {
            // SAFETY: contract guarantees bytes through the first terminator.
            // A shorter string mismatches at its NUL and stops immediately;
            // a longer string mismatches at ENDPOINT's final NUL. No unbounded
            // scan, string allocation, or unknown-name logging is performed.
            if unsafe { *endpoint.0.add(index) } != *expected {
                exact = false;
                break;
            }
        }
        if exact {
            record(observe());
        }
    }
    Err(E_NOTIMPL.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::WAIT_FAILED,
        System::Threading::{CreateEventW, SetEvent},
    };

    fn reject_without_observation(endpoint: PCSTR, is_static: bool) {
        // SAFETY: callers provide a static terminated byte string or null.
        let result = unsafe {
            reject(
                endpoint,
                is_static.into(),
                || panic!("unmatched name must not observe state"),
                |_| panic!("unmatched name must not log"),
            )
        };
        assert_eq!(result.unwrap_err().code(), E_NOTIMPL);
    }

    #[test]
    fn null_static_short_alias_and_unknown_names_remain_unimplemented_and_unlogged() {
        reject_without_observation(PCSTR::null(), false);
        reject_without_observation(PCSTR::null(), true);
        reject_without_observation(PCSTR(ENDPOINT.as_ptr()), true);
        for name in [
            b"\0".as_slice(),
            b"W\0",
            b"WebAuthN\0",
            b"webauthn_channel\0",
            b"WebAuthn_Channel\0",
            b"WebAuthN_Channel.extra\0",
            b" WebAuthN_Channel\0",
            b"WebAuthN_Channel \0",
            b"\xff\0",
        ] {
            reject_without_observation(PCSTR(name.as_ptr()), false);
        }
    }

    #[test]
    fn exact_dynamic_name_records_once_and_keeps_original_hresult() {
        let mut observations = 0;
        let mut records = Vec::new();
        // SAFETY: constant contains the exact terminated endpoint name.
        let result = unsafe {
            reject(
                PCSTR(ENDPOINT.as_ptr()),
                false.into(),
                || {
                    observations += 1;
                    Snapshot(0x155)
                },
                |snapshot| records.push(snapshot.bits()),
            )
        };
        assert_eq!(result.unwrap_err().code(), E_NOTIMPL);
        assert_eq!(observations, 1);
        assert_eq!(records, [0x155]);
    }

    #[test]
    fn metadata_observation_does_not_advance_logon_close_or_revoke_state() {
        let events: [Event; 4] = std::array::from_fn(|_| {
            // SAFETY: test-owned unnamed manual events, no provider connection.
            Event(unsafe { CreateEventW(None, true, false, None).unwrap() })
        });
        let session = AtomicU32::new(u32::MAX);
        let read = || Snapshot::read(&events[0], &events[1], &events[2], &events[3], &session, 8);
        for _ in 0..2 {
            assert_eq!(read().bits(), 0);
        }
        // SAFETY: only test-owned events are changed by this fixture.
        unsafe { SetEvent(events[0].0).unwrap() };
        session.store(8, Ordering::Release);
        for _ in 0..2 {
            assert_eq!(read().bits(), 1 | (1 << 8));
        }
        session.store(u32::MAX, Ordering::Release);
        // SAFETY: simulate Close, Revoke and controller-exit observations with
        // retained manual-reset events; no service or process is stopped.
        unsafe {
            for event in &events[1..] {
                SetEvent(event.0).unwrap();
            }
        }
        for _ in 0..2 {
            let mut seen = None;
            // SAFETY: the constant is valid for the whole callback-like call.
            let result = unsafe {
                reject(PCSTR(ENDPOINT.as_ptr()), false.into(), read, |metadata| {
                    seen = Some(metadata.bits())
                })
            };
            assert_eq!(result.unwrap_err().code(), E_NOTIMPL);
            assert_eq!(seen, Some(1 | (1 << 2) | (1 << 4) | (1 << 6)));
            assert_eq!(session.load(Ordering::Acquire), u32::MAX);
        }
    }

    #[test]
    fn failed_lifetime_observation_is_unknown_not_live_or_signaled() {
        assert_eq!(observed(WAIT_FAILED), 2);
        assert_eq!(observed(WAIT_EVENT(0x80)), 2);
        assert_eq!(observed(WAIT_TIMEOUT), 0);
        assert_eq!(observed(WAIT_OBJECT_0), 1);
    }
}
