//! Dynamic `WebAuthN_Channel` admission and session-bound WTS pipe handoff.
//!
//! Microsoft documents `szEndpointName` as a NUL-terminated input string:
//! <https://learn.microsoft.com/windows/win32/api/wtsprotocol/nf-wtsprotocol-iwrdsprotocolconnection-createvirtualchannel>.
//! The exact channel name is MS-RDPEWA section 2.1 (Transport):
//! <https://learn.microsoft.com/openspecs/windows_protocols/ms-rdpewa/208970f6-5bea-4124-8ec0-38f0c317d9b1>.
use super::Event;
use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, E_ACCESSDENIED, E_NOTIMPL, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
            ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WAIT_EVENT,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT},
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING, READ_CONTROL,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::{GetNamedPipeServerSessionId, WaitNamedPipeW},
            Threading::WaitForSingleObject,
        },
    },
    core::{BOOL, PCSTR, PCWSTR, PWSTR, Result},
};

const ENDPOINT: &[u8] = b"WebAuthN_Channel\0";
pub(super) const CALLBACK: &str = "Connection.WebAuthNChannel.RequestObserved.MetadataV1";
pub(super) const OPENED_CALLBACK: &str = "Connection.WebAuthNChannel.Opened";
const ADMITTED_BITS: u16 = 1 | (1 << 8);

/// Existing log `value` field, versioned by the fixed callback name:
/// bits 0..1 = internal LogonNotify-confirmed manual event;
/// bits 2..3 = internal Close-confirmed manual event;
/// bits 4..5 = coordinator Revoke event;
/// bits 6..7 = retained controller process exit;
/// bit 8 = existing callback session still equals this run's target session.
/// Each two-bit observation is 0=unsignaled, 1=signaled, 2=unknown.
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

    /// True only when LogonNotify is confirmed, Close and Revoke are unsignaled,
    /// the retained coordinator process is still alive, and session matches target.
    pub(super) fn is_admissible(self) -> bool {
        self.0 == ADMITTED_BITS
    }
}

fn observed(wait: WAIT_EVENT) -> u16 {
    match wait {
        WAIT_TIMEOUT => 0,
        WAIT_OBJECT_0 => 1,
        _ => 2,
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: closes an exclusively owned Win32 HANDLE if not transferred to WTS.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: releases the security descriptor allocated by GetSecurityInfo.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: ConvertSidToStringSidW allocates a LocalFree-managed UTF-16 buffer.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
    }
    // SAFETY: text is NUL-terminated for the lifetime of the LocalAlloc buffer.
    let parsed = unsafe { text.to_string() };
    // SAFETY: releases the string buffer allocated by ConvertSidToStringSidW.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
    }
    Ok(parsed?)
}

/// Open the host's run-scoped WebAuthn pipe and transfer ownership of the raw
/// overlapped `HANDLE` to `TermService`. If the host has not opened the passkey
/// pipe (`ERROR_FILE_NOT_FOUND`), returns `E_NOTIMPL` immediately.
pub(super) fn open_for_wts(pipe_path: &str, session: u32, user_sid: &str) -> Result<usize> {
    let wide: Vec<u16> = pipe_path.encode_utf16().chain(Some(0)).collect();
    let deadline = Instant::now() + Duration::from_secs(2);
    let handle = loop {
        // SAFETY: wide is NUL-terminated; SECURITY_IDENTIFICATION prevents the pipe
        // server from impersonating TermService when opening the endpoint.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0 | READ_CONTROL.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match opened {
            Ok(h) => break OwnedHandle(h),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                return Err(E_NOTIMPL.into());
            }
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ERROR_SEM_TIMEOUT.into());
                }
                // SAFETY: waits for the listener to re-arm the next pipe instance.
                unsafe {
                    WaitNamedPipeW(PCWSTR(wide.as_ptr()), left.as_millis().max(1) as u32).ok()?;
                }
            }
            Err(_) => return Err(E_NOTIMPL.into()),
        }
    };

    let mut actual_session = 0u32;
    // SAFETY: queries the kernel-verified session ID of the named pipe server.
    unsafe {
        GetNamedPipeServerSessionId(handle.0, &mut actual_session)?;
    }
    if actual_session != session {
        return Err(E_ACCESSDENIED.into());
    }

    let mut owner = PSID::default();
    let mut sd = Descriptor(PSECURITY_DESCRIPTOR::default());
    // SAFETY: reads the kernel object's owner SID into LocalFree-backed descriptor sd.
    unsafe {
        GetSecurityInfo(
            handle.0,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd.0),
        )
        .ok()?;
    }
    if sid_text(owner)? != user_sid {
        return Err(E_ACCESSDENIED.into());
    }

    let raw = handle.0.0 as usize;
    std::mem::forget(handle);
    Ok(raw)
}

/// # Safety
/// A non-null dynamic endpoint must satisfy the documented COM contract: a
/// readable NUL-terminated string for the duration of the call. Static and null
/// requests are rejected without dereferencing the pointer.
pub(super) unsafe fn dispatch(
    endpoint: PCSTR,
    is_static: BOOL,
    observe: impl FnOnce() -> Snapshot,
    record: impl FnOnce(Snapshot),
    open_admitted: impl FnOnce() -> Result<usize>,
) -> Result<usize> {
    if !is_static.as_bool() && !endpoint.is_null() {
        let mut exact = true;
        for (index, expected) in ENDPOINT.iter().enumerate() {
            // SAFETY: contract guarantees bytes through the first terminator.
            if unsafe { *endpoint.0.add(index) } != *expected {
                exact = false;
                break;
            }
        }
        if exact {
            let snapshot = observe();
            record(snapshot);
            if snapshot.is_admissible() {
                return open_admitted();
            }
        }
    }
    Err(E_NOTIMPL.into())
}

#[cfg(test)]
pub(super) unsafe fn reject(
    endpoint: PCSTR,
    is_static: BOOL,
    observe: impl FnOnce() -> Snapshot,
    record: impl FnOnce(Snapshot),
) -> Result<usize> {
    // SAFETY: forwards caller contract to dispatch with an unimplemented fallback.
    unsafe {
        dispatch(endpoint, is_static, observe, record, || {
            Err(E_NOTIMPL.into())
        })
    }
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
    fn only_exact_live_session_snapshot_is_admitted_to_open_pipe() {
        let mut opened = 0;
        // SAFETY: constant contains the exact terminated endpoint name.
        let ok = unsafe {
            dispatch(
                PCSTR(ENDPOINT.as_ptr()),
                false.into(),
                || Snapshot(ADMITTED_BITS),
                |_| {},
                || {
                    opened += 1;
                    Ok(0x1234)
                },
            )
        };
        assert_eq!(ok.unwrap(), 0x1234);
        assert_eq!(opened, 1);

        for rejected_bits in [
            0u16,
            1u16,
            ADMITTED_BITS | (1 << 2),
            ADMITTED_BITS | (1 << 4),
            ADMITTED_BITS | (1 << 6),
        ] {
            // SAFETY: constant contains the exact terminated endpoint name.
            let res = unsafe {
                dispatch(
                    PCSTR(ENDPOINT.as_ptr()),
                    false.into(),
                    || Snapshot(rejected_bits),
                    |_| {},
                    || panic!("inadmissible snapshot {rejected_bits:#x} must not open pipe"),
                )
            };
            assert_eq!(res.unwrap_err().code(), E_NOTIMPL);
        }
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
