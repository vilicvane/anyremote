//! A single outstanding event request, with cancellation sharing the native wait.
use super::Failure;
use anyhow::{Result, bail, ensure};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_NOTIMPL, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::MediaFoundation::*,
        System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject},
    },
    core::{HRESULT, Interface, Ref, implement},
};

struct Event(HANDLE);
// SAFETY: Kernel events permit concurrent waits/signals. The last Arc closes the
// handle, so no waiter or signaler can observe a prematurely closed handle.
unsafe impl Send for Event {}
// SAFETY: All operations on a kernel event are synchronized by Windows.
unsafe impl Sync for Event {}
impl Event {
    fn new(manual: bool) -> windows::core::Result<Self> {
        // SAFETY: Creates an unnamed event without borrowed security data.
        unsafe { CreateEventW(None, manual, false, None).map(Self) }
    }
    fn signal(&self) -> windows::core::Result<()> {
        // SAFETY: This instance owns a live event handle.
        unsafe { SetEvent(self.0) }
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: This is the final owner of the event handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// A sticky cancellation signal shared with a codec's event wait.
/// Clones may signal from another thread; create a new token to start new work.
#[derive(Clone)]
pub struct Cancellation(Arc<Event>);
impl Cancellation {
    /// Creates an initially unsignaled cancellation token.
    pub fn new() -> windows::core::Result<Self> {
        Ok(Self(Arc::new(Event::new(true)?)))
    }
    /// Wakes current waits and rejects subsequent work using this token.
    pub fn cancel(&self) -> windows::core::Result<()> {
        self.0.signal()
    }
    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        // SAFETY: The token retains its live event for this nonblocking query.
        unsafe { WaitForSingleObject(self.0.0, 0) == WAIT_OBJECT_0 }
    }
}

pub(crate) struct Wait<'a> {
    pub deadline: Instant,
    pub cancellation: &'a Cancellation,
}

#[implement(IMFAsyncCallback)]
struct SampleReleased(Arc<Event>);
impl IMFAsyncCallback_Impl for SampleReleased_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }
    fn Invoke(&self, _: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        // A late callback owns only its kernel event, never the transform or MF
        // runtime. Cancellation may already have retired the waiting decoder.
        self.0.signal()
    }
}

/// One ownership notification, armed only after a synchronous decoder reports
/// NEED_MORE_INPUT. Release is a reason to inspect output again, not proof that
/// an output exists. It never permits another input or an unbounded retry.
pub(super) struct SampleRelease(Arc<Event>);
impl SampleRelease {
    pub(super) fn new(input: IMFSample) -> Result<Self> {
        let event = Arc::new(Event::new(false)?);
        let callback: IMFAsyncCallback = SampleReleased(event.clone()).into();
        let tracked: IMFTrackedSample = input.cast()?;
        // SAFETY: Only this decoder arms this fresh sample, exactly once. The
        // tracked sample retains the callback until all other sample refs drop.
        unsafe { tracked.SetAllocator(&callback, None)? };
        drop(tracked);
        drop(input);
        Ok(Self(event))
    }
    pub(super) fn wait(&self, wait: &Wait<'_>) -> Result<()> {
        wait.ready(&self.0)
    }
}

impl Wait<'_> {
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(Failure::Cancelled.into());
        }
        if Instant::now() >= self.deadline {
            return Err(Failure::Deadline.into());
        }
        Ok(())
    }
    fn ready(&self, event: &Event) -> Result<()> {
        loop {
            self.check()?;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            // Round up to avoid a polling tail shorter than one millisecond.
            let millis = remaining.as_millis().saturating_add(u128::from(
                !remaining.subsec_nanos().is_multiple_of(1_000_000),
            ));
            let timeout = millis.min(u128::from(u32::MAX - 1)) as u32;
            // SAFETY: Both handles remain owned throughout this bounded wait.
            let result = unsafe {
                WaitForMultipleObjects(&[self.cancellation.0.0, event.0], false, timeout)
            };
            if result == WAIT_OBJECT_0 {
                return Err(Failure::Cancelled.into());
            }
            if result.0 == WAIT_OBJECT_0.0 + 1 {
                self.check()?;
                return Ok(());
            }
            if result == WAIT_TIMEOUT {
                continue;
            }
            if result == WAIT_FAILED {
                return Err(windows::core::Error::from_thread().into());
            }
            bail!("unexpected codec event wait result {}", result.0);
        }
    }
}

struct Mailbox {
    generator: Option<IMFMediaEventGenerator>,
    value: Option<std::result::Result<u32, HRESULT>>,
}
struct Shared {
    mailbox: Mutex<Mailbox>,
    ready: Event,
}
// SAFETY: Only an asynchronous MFT's free-threaded event generator enters this
// private type. Access and final release are serialized with its mutex; Invoke
// runs on MF's MTA worker queue and close runs on the owner's MTA thread.
unsafe impl Send for Shared {}
// SAFETY: Every COM operation uses the mailbox mutex; the event handle itself
// supports concurrent signals and waits. No interface escapes the lock.
unsafe impl Sync for Shared {}
#[implement(IMFAsyncCallback)]
struct Callback(Arc<Shared>);
impl IMFAsyncCallback_Impl for Callback_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }
    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        let mut state = self.0.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        let Some(generator) = &state.generator else {
            return Ok(());
        };
        let value = result
            .ok()
            .and_then(|result| {
                // SAFETY: This is the callback for the one outstanding request.
                let event = unsafe { generator.EndGetEvent(result)? };
                // SAFETY: The returned event is live and read only in this scope.
                unsafe {
                    event.GetStatus()?.ok()?;
                    event.GetType()
                }
            })
            .map_err(|error| error.code());
        // No next request is armed until this slot has been consumed.
        state.value = Some(value);
        self.0.ready.signal()
    }
}

pub(super) struct Events {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    shared: Arc<Shared>,
    inputs: u32,
}
impl Events {
    pub(super) fn new(transform: &IMFTransform) -> Result<Self> {
        let generator: IMFMediaEventGenerator = transform.cast()?;
        let shared = Arc::new(Shared {
            mailbox: Mutex::new(Mailbox {
                generator: Some(generator.clone()),
                value: None,
            }),
            ready: Event::new(false)?,
        });
        let callback: IMFAsyncCallback = Callback(shared.clone()).into();
        let result = Self {
            generator,
            callback,
            shared,
            inputs: 0,
        };
        result.arm()?;
        Ok(result)
    }
    fn arm(&self) -> Result<()> {
        // SAFETY: Callback and generator are retained until shutdown; one request.
        unsafe {
            self.generator.BeginGetEvent(&self.callback, None)?;
        }
        Ok(())
    }
    fn next(&mut self, wait: &Wait<'_>) -> Result<u32> {
        wait.ready(&self.shared.ready)?;
        let value = self
            .shared
            .mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .value
            .take()
            .ok_or_else(|| anyhow::anyhow!("codec event signaled without a value"))?
            .map_err(windows::core::Error::from_hresult)?;
        self.arm()?;
        Ok(value)
    }
    pub(super) fn input(&mut self, wait: &Wait<'_>) -> Result<()> {
        while self.inputs == 0 {
            match self.next(wait)? {
                value if value == METransformNeedInput.0 as u32 => self.inputs += 1,
                value if value == METransformHaveOutput.0 as u32 => {
                    bail!("codec returned delayed output before the next input")
                }
                value
                    if value == MEError.0 as u32 || value == METransformDrainComplete.0 as u32 =>
                {
                    bail!("unexpected codec event {value}")
                }
                _ => {}
            }
        }
        self.inputs -= 1;
        Ok(())
    }
    pub(super) fn output(&mut self, wait: &Wait<'_>) -> Result<()> {
        loop {
            match self.next(wait)? {
                value if value == METransformHaveOutput.0 as u32 => return Ok(()),
                value if value == METransformNeedInput.0 as u32 => {
                    self.inputs += 1;
                    // This bounds readiness credits, not an input frame queue.
                    ensure!(self.inputs <= 16, "excess codec readiness credits");
                }
                value
                    if value == MEError.0 as u32 || value == METransformDrainComplete.0 as u32 =>
                {
                    bail!("unexpected codec event {value}")
                }
                _ => {}
            }
        }
    }
    pub(super) fn close(&self) {
        // Synchronizes with any active callback. Future callbacks hold no COM
        // interface and do not touch MF after the owner's Runtime is dropped.
        let generator = self
            .shared
            .mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generator
            .take();
        drop(generator);
    }
}
impl Drop for Events {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
