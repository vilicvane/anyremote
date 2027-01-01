//! One bounded asynchronous request. Text and interface pointers never share a buffer.
use anyhow::{Result, ensure};
use anyremote_text::{Operation, Reply};
use serde::{Deserialize, Serialize};
use std::{
    mem::size_of,
    sync::atomic::{AtomicU32, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Memory::*, Threading::*},
    },
    core::PCWSTR,
};
const BYTES: usize = 131072;
const HALF: usize = 65536;
// Keep the shared-memory header magic stable across backward-compatible
// `Header` updates: already-running target apps retain the previously loaded
// `anyremote_windows_text_tip.dll` under the same module basename after an
// in-place host service update and check this exact magic value.
const MAGIC: u32 = 0x494d4501;
const STATE_PENDING: u32 = 0;
const STATE_CLAIMED: u32 = 1;
const STATE_CANCELLED_UNCLAIMED: u32 = 2;
const STATE_CLAIMED_CANCELLED: u32 = 3;
#[derive(Debug)]
pub(crate) enum WaitError {
    Cancelled,
    Deadline,
    Native(windows::core::Error),
}
impl std::fmt::Display for WaitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("text wait cancelled by lease revocation"),
            Self::Deadline => formatter.write_str("text edit deadline elapsed"),
            Self::Native(error) => write!(formatter, "text wait failed: {error}"),
        }
    }
}
impl std::error::Error for WaitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(error) => Some(error),
            Self::Cancelled | Self::Deadline => None,
        }
    }
}
fn wait_result(
    result: WAIT_EVENT,
    has_stop: bool,
    native_error: Option<windows::core::Error>,
) -> std::result::Result<(), WaitError> {
    if result == WAIT_FAILED {
        return Err(WaitError::Native(native_error.unwrap_or_else(|| {
            windows::core::Error::from_hresult(E_UNEXPECTED)
        })));
    }
    if has_stop && result == WAIT_OBJECT_0 {
        return Err(WaitError::Cancelled);
    }
    if result == WAIT_TIMEOUT {
        return Err(WaitError::Deadline);
    }
    let completed = WAIT_EVENT(WAIT_OBJECT_0.0 + u32::from(has_stop));
    if result == completed {
        Ok(())
    } else {
        Err(WaitError::Native(windows::core::Error::new(
            E_UNEXPECTED,
            format!("unexpected text event wait status {:#x}", result.0),
        )))
    }
}
#[derive(Serialize, Deserialize)]
pub enum Command {
    Attach {
        notice: String,
        lease: [u64; 2],
        marker: String,
        value: u64,
    },
    Invoke {
        lease: [u64; 2],
        operation: Operation,
    },
    Detach {
        lease: [u64; 2],
    },
}
impl Command {
    pub(crate) fn wait_for_reply(
        &self,
        mapping: &Mapping,
        stop: HANDLE,
        remaining: std::time::Duration,
    ) -> Result<Reply> {
        // After dispatch the attach reply establishes whether the target took
        // ownership. Revocation still reaches the target through its own event.
        // Use the remaining original deadline, as we do for detach.
        let stop = matches!(self, Self::Invoke { .. }).then_some(stop);
        mapping.wait_or_stop(stop, remaining)
    }
}
#[repr(C)]
struct Header {
    magic: u32,
    pid: u32,
    tid: u32,
    owner: u32,
    request: u32,
    response: AtomicU32,
    state: AtomicU32,
}
pub struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    event: HANDLE,
}
impl Mapping {
    #[cfg(test)]
    pub fn name(owner: u32, nonce: u64) -> String {
        format!("Local\\AnyRemote.Text.{owner}.{nonce:016x}")
    }
    fn map(handle: HANDLE, event: HANDLE) -> Result<Self> {
        // SAFETY: The owned mapping handle has BYTES capacity and the requested view is exactly that bounded size.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, BYTES) };
        if view.Value.is_null() {
            // SAFETY: Mapping failed; these owned handles have not been transferred to any view.
            unsafe {
                let _ = CloseHandle(handle);
                let _ = CloseHandle(event);
            }
            anyhow::bail!("map IME request");
        }
        Ok(Self {
            handle,
            view,
            event,
        })
    }
    pub fn create(name: &str, pid: u32, tid: u32, command: &Command) -> Result<Self> {
        let bytes = serde_json::to_vec(command)?;
        ensure!(
            bytes.len() <= HALF - size_of::<Header>(),
            "IME request too large"
        );
        let n = wide(name);
        let e = wide(&format!("{name}.done"));
        // SAFETY: Names are NUL terminated; new mappings/events reject collisions before initializing their bounded storage.
        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR(e.as_ptr()))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(event);
                anyhow::bail!("IME event collision");
            }
            let handle = match CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                BYTES as u32,
                PCWSTR(n.as_ptr()),
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(e.into());
                }
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(event);
                let _ = CloseHandle(handle);
                anyhow::bail!("IME mapping collision");
            }
            let this = Self::map(handle, event)?;
            this.view.Value.cast::<Header>().write(Header {
                magic: MAGIC,
                pid,
                tid,
                owner: GetCurrentProcessId(),
                request: bytes.len() as u32,
                response: AtomicU32::new(0),
                state: AtomicU32::new(STATE_PENDING),
            });
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                this.view.Value.cast::<u8>().add(size_of::<Header>()),
                bytes.len(),
            );
            Ok(this)
        }
    }
    pub fn open(name: &str) -> Result<Self> {
        let n = wide(name);
        let e = wide(&format!("{name}.done"));
        // SAFETY: Names are NUL terminated; failures close any partially acquired handles before returning.
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(n.as_ptr()))?;
            let event = match OpenEventW(
                EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                false,
                PCWSTR(e.as_ptr()),
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(handle);
                    return Err(e.into());
                }
            };
            Self::map(handle, event)
        }
    }
    fn header(&self) -> &Header {
        // SAFETY: MapViewOfFile returned aligned storage of BYTES, exceeding the Header size, retained by self.
        unsafe { &*self.view.Value.cast::<Header>() }
    }
    pub fn command(&self, owner: u32) -> Result<Command> {
        let h = self.header();
        ensure!(
            h.magic == MAGIC
                && h.pid == std::process::id()
                // SAFETY: GetCurrentThreadId reads only this thread identity.
                && h.tid == unsafe { GetCurrentThreadId() }
                && h.owner == owner,
            "IME request identity mismatch"
        );
        let len = h.request as usize;
        ensure!(
            len > 0 && len <= HALF - size_of::<Header>(),
            "invalid IME request length"
        );
        // SAFETY: The request length was checked against the immutable request half of this retained mapping.
        Ok(serde_json::from_slice(unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<u8>().add(size_of::<Header>()), len)
        })?)
    }
    /// Atomically claims a pending request inside the target hook before any
    /// TSF or window state is touched. Returns `false` if the controller already
    /// cancelled the unclaimed request.
    pub fn try_claim(&self) -> bool {
        self.header()
            .state
            .compare_exchange(
                STATE_PENDING,
                STATE_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Atomically cancels a request that the target hook has never claimed.
    /// Returning `true` proves no hook code ever entered `attach`/`request`,
    /// and prevents any later hook invocation from claiming it.
    pub fn try_cancel_unclaimed(&self) -> bool {
        self.header()
            .state
            .compare_exchange(
                STATE_PENDING,
                STATE_CANCELLED_UNCLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn has_response(&self) -> bool {
        self.header().response.load(Ordering::Acquire) != 0
    }

    pub fn cancelled(&self) -> bool {
        matches!(
            self.header().state.load(Ordering::Acquire),
            STATE_CANCELLED_UNCLAIMED | STATE_CLAIMED_CANCELLED
        )
    }

    pub fn cancel(&self) {
        #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
        let _ = self
            .header()
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(match current {
                    STATE_PENDING => STATE_CANCELLED_UNCLAIMED,
                    STATE_CLAIMED => STATE_CLAIMED_CANCELLED,
                    other => other,
                })
            });
    }
    pub fn write(&self, reply: &Reply) -> Result<()> {
        reply.validate()?;
        let data = serde_json::to_vec(reply)?;
        ensure!(data.len() <= HALF, "IME response too large");
        ensure!(
            self.header()
                .response
                .compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "text request already completed"
        );
        // SAFETY: The serialized response fits HALF; only the service writes the response half before publishing its length.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.view.Value.cast::<u8>().add(HALF),
                data.len(),
            );
        }
        self.header()
            .response
            .store(data.len() as u32, Ordering::Release);
        // SAFETY: This mapping retains the response event until both views have finished.
        unsafe {
            SetEvent(self.event)?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn wait(&self) -> Result<Reply> {
        self.wait_or_stop(None, std::time::Duration::from_secs(3))
    }
    pub fn wait_or_stop(
        &self,
        stop: Option<HANDLE>,
        timeout: std::time::Duration,
    ) -> Result<Reply> {
        // A zero-duration wait still checks the events. Revocation has priority
        // over completion and deadline, including when both events are signaled.
        let timeout = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: All waited event handles are retained; timeout is bounded and cancellation has priority.
        let result = unsafe {
            if let Some(stop) = stop {
                WaitForMultipleObjects(&[stop, self.event], false, timeout)
            } else {
                WaitForSingleObject(self.event, timeout)
            }
        };
        // SAFETY: capture GetLastError immediately after the failed wait, before
        // any other native call can overwrite its thread-local value.
        let native_error = (result == WAIT_FAILED).then(windows::core::Error::from_thread);
        if let Err(error) = wait_result(result, stop.is_some(), native_error) {
            self.cancel();
            return Err(error.into());
        }
        let len = self.header().response.load(Ordering::Acquire) as usize;
        ensure!(len > 0 && len <= HALF, "invalid IME response length");
        // SAFETY: The acquire-loaded response length is bounded by HALF before reading the response half.
        let reply: Reply = serde_json::from_slice(unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<u8>().add(HALF), len)
        })?;
        reply.validate()?;
        Ok(reply)
    }
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: No borrowed view escapes self; each mapping/event handle is closed exactly once.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_text::Context;
    fn request() -> (String, Mapping) {
        request_for(&Command::Invoke {
            lease: [1, 2],
            operation: Operation::Snapshot,
        })
    }
    fn request_for(command: &Command) -> (String, Mapping) {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let name = Mapping::name(
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed) as u64,
        );
        let map = Mapping::create(
            &name,
            std::process::id(),
            // SAFETY: GetCurrentThreadId reads only this test thread identity.
            unsafe { GetCurrentThreadId() },
            command,
        )
        .unwrap();
        (name, map)
    }
    #[test]
    fn revoked_dispatched_attach_retains_the_target_reply_and_requires_proof() {
        let attach = Command::Attach {
            notice: String::from("test"),
            lease: [1, 2],
            marker: String::from("target"),
            value: 1,
        };
        // SAFETY: The unnamed, signaled event belongs to this test.
        let stop = unsafe { CreateEventW(None, true, true, None).unwrap() };
        for accepted in [false, true] {
            let (_name, mapping) = request_for(&attach);
            let reply = if accepted {
                Reply::accepted(Context::default())
            } else {
                Reply::rejected(
                    anyremote_text::Failure::new(
                        anyremote_text::FailureKind::Cancelled,
                        "revoked before ownership",
                    ),
                    Context::default(),
                )
            };
            mapping.write(&reply).unwrap();
            let received = attach
                .wait_for_reply(&mapping, stop, std::time::Duration::ZERO)
                .unwrap();
            assert_eq!(received, reply);
        }
        let (_name, absent) = request_for(&attach);
        let error = attach
            .wait_for_reply(&absent, stop, std::time::Duration::ZERO)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WaitError>(),
            Some(WaitError::Deadline)
        ));
        // SAFETY: There are no pending waits on this test-owned handle.
        unsafe { CloseHandle(stop).unwrap() };
    }
    #[test]
    fn snapshot_shutdown_cancels_pending_and_completed_reads() {
        let (_name, pending) = request();
        // SAFETY: CreateEventW creates an unnamed owned test event without pointer arguments.
        let stop = unsafe { CreateEventW(None, true, true, None).unwrap() };
        let error = pending
            .wait_or_stop(Some(stop), std::time::Duration::from_secs(1))
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WaitError>(),
            Some(WaitError::Cancelled)
        ));
        assert!(pending.cancelled());
        let (_name, completed) = request();
        completed
            .write(&Reply {
                accepted: true,
                failure: None,
                detail: "snapshot".into(),
                context: Context::default(),
            })
            .unwrap();
        // Shutdown wins even when completion is already signaled, so a disposed
        // connection cannot publish late context or wait for another edit grant.
        let error = completed
            .wait_or_stop(Some(stop), std::time::Duration::ZERO)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WaitError>(),
            Some(WaitError::Cancelled)
        ));
        assert!(completed.cancelled());
        // SAFETY: The stop event was created by this test and is no longer in use.
        unsafe {
            CloseHandle(stop).unwrap();
        }
    }
    #[test]
    fn deadline_and_native_wait_failure_remain_distinct_from_cancellation() {
        let (_name, pending) = request();
        let error = pending
            .wait_or_stop(None, std::time::Duration::ZERO)
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<WaitError>(),
            Some(WaitError::Deadline)
        ));
        assert!(pending.cancelled());
        // Deterministically inject the native failure status; waiting on a bad
        // handle itself can raise a debugger exception on Windows.
        let code = ERROR_INVALID_HANDLE.to_hresult();
        let error = wait_result(
            WAIT_FAILED,
            true,
            Some(windows::core::Error::from_hresult(code)),
        )
        .unwrap_err();
        assert!(matches!(error, WaitError::Native(error) if error.code() == code));
        assert!(wait_result(WAIT_OBJECT_0, false, None).is_ok());
        assert!(wait_result(WAIT_EVENT(WAIT_OBJECT_0.0 + 1), true, None).is_ok());
    }
    #[test]
    fn mappings_validate_identity_collision_and_completion() {
        let (name, controller) = request();
        assert!(Mapping::create(&name, 0, 0, &Command::Detach { lease: [1, 2] }).is_err());
        let target = Mapping::open(&name).unwrap();
        assert!(target.command(std::process::id() + 1).is_err());
        assert!(matches!(
            target.command(std::process::id()).unwrap(),
            Command::Invoke {
                operation: Operation::Snapshot,
                ..
            }
        ));
        assert!(!target.cancelled());
        controller.cancel();
        assert!(target.cancelled());
        let reply = Reply {
            accepted: false,
            failure: Some(anyremote_text::Failure::new(
                anyremote_text::FailureKind::Cancelled,
                "cancelled",
            )),
            detail: "cancelled".into(),
            context: Context::default(),
        };
        target.write(&reply).unwrap();
        assert_eq!(controller.wait().unwrap(), reply);
    }

    #[test]
    fn tip_ipc_header_preserves_v2_magic_and_layout() {
        // Already-running host processes retain the pre-update TIP DLL under
        // the same module basename until restarted, so MAGIC and the 7-field
        // repr(C) Header layout must stay backward-compatible.
        assert_eq!(MAGIC, 0x494d4501);
        assert_eq!(size_of::<Header>(), 28);

        let (_name, controller) = request();
        // SAFETY: this test exclusively owns the writable Header in `controller`.
        unsafe {
            let header = &*controller.view.Value.cast::<Header>();
            assert_eq!(header.magic, 0x494d4501);
            assert_eq!(header.state.load(Ordering::Acquire), STATE_PENDING);
            assert_eq!(header.response.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn unclaimed_cancel_and_claim_are_mutually_exclusive() {
        let (name, controller) = request();
        let target = Mapping::open(&name).unwrap();
        assert!(controller.try_cancel_unclaimed());
        assert!(controller.cancelled());
        assert!(target.cancelled());
        assert!(!target.try_claim());

        let (name2, controller2) = request();
        let target2 = Mapping::open(&name2).unwrap();
        assert!(target2.try_claim());
        assert!(!controller2.try_cancel_unclaimed());
        assert!(!target2.cancelled());
        controller2.cancel();
        assert!(target2.cancelled());
        assert!(!controller2.try_cancel_unclaimed());
    }
    #[test]
    fn mapping_rejects_truncated_oversized_and_wrong_target_requests() {
        let (name, map) = request();
        let target = Mapping::open(&name).unwrap();
        // SAFETY: This test exclusively owns the writable mapping; deliberate corruptions remain within Header.
        unsafe {
            let h = map.view.Value.cast::<Header>();
            (*h).request = u32::MAX;
            assert!(target.command(std::process::id()).is_err());
            (*h).request = 1;
            assert!(target.command(std::process::id()).is_err());
            (*h).tid = 0;
            assert!(target.command(std::process::id()).is_err());
        }
        assert!(
            Mapping::create(
                &(name + ".oversize"),
                0,
                0,
                &Command::Attach {
                    notice: "x".repeat(HALF),
                    lease: [1, 2],
                    marker: "test".into(),
                    value: 1
                }
            )
            .is_err()
        );
    }
}
