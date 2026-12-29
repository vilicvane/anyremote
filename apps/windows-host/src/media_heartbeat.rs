//! Lock-free anonymous shared-memory supervision heartbeat between `MediaProcess`
//! and `media_worker`. Replaces per-frame `Busy`/`Encoding`/`Encoded` JSON pipe
//! round-trips with nanosecond `AtomicU64` timestamps while preserving identical
//! hang-detection deadlines.

use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    mem::{align_of, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, INVALID_HANDLE_VALUE, SetHandleInformation,
        },
        Security::SECURITY_ATTRIBUTES,
        System::{
            Memory::{
                CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
                PAGE_READWRITE, UnmapViewOfFile,
            },
            SystemInformation::GetTickCount64,
        },
    },
    core::PCWSTR,
};

#[repr(C, align(64))]
struct HeartbeatSlots {
    /// Nonzero monotonic tick (`GetTickCount64().max(1)`) while the worker's
    /// main thread is inside a native WGC/Win32 operation; `0` when idle.
    busy_since_ms: AtomicU64,
    /// Longest completed native operation duration observed (catches a hang
    /// that unblocked just before the supervisor polled).
    max_busy_duration_ms: AtomicU64,
    /// Nonzero monotonic tick while the encoder thread is inside an encode job;
    /// `0` when idle.
    encode_since_ms: AtomicU64,
    /// Longest completed encode duration observed after the first frame.
    max_encode_duration_ms: AtomicU64,
    /// Attachment ID currently encoding (diagnostic only; `0` when idle).
    encode_attachment: AtomicU64,
    /// `1` once at least one frame has finished encoding.
    encoded_any: AtomicU64,
}

pub(crate) struct MediaHeartbeat {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    handle: OwnedHandle,
}

// SAFETY: All cross-thread and cross-process access to the mapped page goes
// exclusively through `AtomicU64` operations on `HeartbeatSlots`, and `view`
// stays mapped until `Drop`.
unsafe impl Send for MediaHeartbeat {}
// SAFETY: Shared references perform only lock-free atomic reads/writes.
unsafe impl Sync for MediaHeartbeat {}

impl MediaHeartbeat {
    /// Allocate a zero-initialized anonymous shared-memory page inheritable by
    /// the spawned `media_worker` child process.
    pub(crate) fn create() -> Result<Self> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        // SAFETY: Valid anonymous page-file-backed section with inheritable handle.
        let raw = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                0,
                size_of::<HeartbeatSlots>() as u32,
                PCWSTR::null(),
            )
        }
        .context("create media supervision heartbeat section")?;
        // SAFETY: `CreateFileMappingW` returned a newly owned kernel handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        Self::map(handle)
    }

    /// Attach to an inherited anonymous section handle passed by `MediaProcess`.
    pub(crate) fn open_inherited(raw_handle: usize) -> Result<Self> {
        ensure!(raw_handle != 0, "null media heartbeat handle");
        // SAFETY: Handle value was inherited from parent `MediaProcess::create`
        // exclusively for this child worker process.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw_handle as *mut c_void) };
        Self::map(handle)
    }

    fn map(handle: OwnedHandle) -> Result<Self> {
        // SAFETY: Live file-mapping handle sized at least `size_of::<HeartbeatSlots>()`.
        let view = unsafe {
            MapViewOfFile(
                HANDLE(handle.as_raw_handle()),
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                size_of::<HeartbeatSlots>(),
            )
        };
        ensure!(
            !view.Value.is_null(),
            "map media supervision heartbeat view: {}",
            windows::core::Error::from_thread()
        );
        ensure!(
            (view.Value as usize).is_multiple_of(align_of::<HeartbeatSlots>()),
            "unaligned media supervision heartbeat mapping"
        );
        Ok(Self { view, handle })
    }

    /// Raw handle integer passed to the child via `--heartbeat-handle`.
    pub(crate) fn raw_handle(&self) -> usize {
        self.handle.as_raw_handle() as usize
    }

    /// Prevent subsequent unrelated child processes from inheriting this handle.
    pub(crate) fn clear_inherit(&self) {
        // SAFETY: Live owned mapping handle.
        let _ = unsafe {
            SetHandleInformation(
                HANDLE(self.handle.as_raw_handle()),
                HANDLE_FLAG_INHERIT.0,
                HANDLE_FLAGS(0),
            )
        };
    }

    fn slots(&self) -> &HeartbeatSlots {
        // SAFETY: `view.Value` was verified non-null, properly aligned, and
        // mapped for at least `size_of::<HeartbeatSlots>()` bytes for `self`'s lifetime.
        unsafe { &*self.view.Value.cast::<HeartbeatSlots>() }
    }

    fn now_ms() -> u64 {
        // SAFETY: Lock-free read of Windows' monotonic tick counter.
        unsafe { GetTickCount64() }.max(1)
    }

    pub(crate) fn begin_busy(&self) -> u64 {
        let started = Self::now_ms();
        self.slots().busy_since_ms.store(started, Ordering::Release);
        started
    }

    pub(crate) fn end_busy(&self, started: u64) {
        let elapsed = Self::now_ms().saturating_sub(started);
        let slots = self.slots();
        slots
            .max_busy_duration_ms
            .fetch_max(elapsed, Ordering::AcqRel);
        slots.busy_since_ms.store(0, Ordering::Release);
    }

    pub(crate) fn begin_encoding(&self, attachment: u64) -> u64 {
        let started = Self::now_ms();
        let slots = self.slots();
        slots.encode_attachment.store(attachment, Ordering::Relaxed);
        slots.encode_since_ms.store(started, Ordering::Release);
        started
    }

    pub(crate) fn end_encoding(&self, started: u64) {
        let elapsed = Self::now_ms().saturating_sub(started);
        let slots = self.slots();
        if slots.encoded_any.load(Ordering::Acquire) != 0 {
            slots
                .max_encode_duration_ms
                .fetch_max(elapsed, Ordering::AcqRel);
        }
        slots.encoded_any.store(1, Ordering::Release);
        slots.encode_attachment.store(0, Ordering::Relaxed);
        slots.encode_since_ms.store(0, Ordering::Release);
    }

    pub(crate) fn has_encoded_any(&self) -> bool {
        self.slots().encoded_any.load(Ordering::Acquire) != 0
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.slots().busy_since_ms.load(Ordering::Acquire) != 0
    }

    pub(crate) fn encoding_attachment(&self) -> Option<u64> {
        let slots = self.slots();
        if slots.encode_since_ms.load(Ordering::Acquire) == 0 {
            return None;
        }
        let att = slots.encode_attachment.load(Ordering::Relaxed);
        (att != 0).then_some(att)
    }

    pub(crate) fn expired(
        &self,
        busy_timeout: Duration,
        encode_timeout: Duration,
    ) -> Option<&'static str> {
        let now = Self::now_ms();
        let slots = self.slots();
        let busy_limit = busy_timeout.as_millis() as u64;
        let encode_limit = encode_timeout.as_millis() as u64;
        let busy_since = slots.busy_since_ms.load(Ordering::Acquire);
        if (busy_since != 0 && now.saturating_sub(busy_since) >= busy_limit)
            || slots.max_busy_duration_ms.load(Ordering::Acquire) >= busy_limit
        {
            return Some("native media operation");
        }
        let encode_since = slots.encode_since_ms.load(Ordering::Acquire);
        if (encode_since != 0 && now.saturating_sub(encode_since) >= encode_limit)
            || slots.max_encode_duration_ms.load(Ordering::Acquire) >= encode_limit
        {
            return Some("encoding");
        }
        None
    }

    pub(crate) fn deadline(
        &self,
        busy_timeout: Duration,
        encode_timeout: Duration,
    ) -> Option<Instant> {
        let now_tick = Self::now_ms();
        let now = Instant::now();
        let slots = self.slots();
        let mut earliest: Option<Instant> = None;
        let mut consider = |started: u64, limit: Duration| {
            if started == 0 {
                return;
            }
            let elapsed = Duration::from_millis(now_tick.saturating_sub(started));
            let target = now + limit.saturating_sub(elapsed);
            earliest = Some(earliest.map_or(target, |cur| cur.min(target)));
        };
        consider(slots.busy_since_ms.load(Ordering::Acquire), busy_timeout);
        consider(
            slots.encode_since_ms.load(Ordering::Acquire),
            encode_timeout,
        );
        earliest
    }
}

impl Drop for MediaHeartbeat {
    fn drop(&mut self) {
        // SAFETY: `self.view` was created by `MapViewOfFile` and is unmapped
        // before `self.handle` closes.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_heartbeat_tracks_busy_and_encode_timeouts() {
        let hb = MediaHeartbeat::create().unwrap();
        assert!(!hb.is_busy());
        assert_eq!(hb.encoding_attachment(), None);
        assert!(
            hb.deadline(Duration::from_secs(15), Duration::from_secs(15))
                .is_none()
        );

        let busy_start = hb.begin_busy();
        assert!(hb.is_busy());
        assert!(
            hb.deadline(Duration::from_secs(15), Duration::from_secs(15))
                .is_some()
        );
        assert_eq!(
            hb.expired(Duration::from_secs(15), Duration::from_secs(15)),
            None
        );
        hb.end_busy(busy_start);
        assert!(!hb.is_busy());

        let enc_start = hb.begin_encoding(42);
        assert_eq!(hb.encoding_attachment(), Some(42));
        assert!(!hb.has_encoded_any());
        hb.end_encoding(enc_start);
        assert_eq!(hb.encoding_attachment(), None);
        assert!(hb.has_encoded_any());

        // Simulate a stalled native call whose timestamp is 20s in the past.
        hb.slots().busy_since_ms.store(
            MediaHeartbeat::now_ms().saturating_sub(20_000).max(1),
            Ordering::Release,
        );
        assert_eq!(
            hb.expired(Duration::from_secs(15), Duration::from_secs(15)),
            Some("native media operation")
        );
        hb.clear_inherit();
    }
}
