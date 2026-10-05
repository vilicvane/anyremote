//! Asynchronous DXGI display feedback. Never wait for a refresh on the UI thread.
//! The refresh timestamp is accepted only when it describes the displayed frame's
//! own refresh count; no extrapolation from nominal Hz (including under VRR).
use crate::frame_latency::CaptureClock;
use anyhow::Result;
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Graphics::{Dwm::DwmFlush, Dxgi::*},
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Threading::{CreateEventW, INFINITE, SetEvent},
        },
    },
    core::{s, w},
};

type WaitClock = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;
// The numeric handle is shared only for waiting/signalling, and closed after
// both the worker and UI owner release Control.
struct StopEvent(usize);
impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut _));
        }
    }
}
fn compositor_clock() -> Option<WaitClock> {
    unsafe {
        GetModuleHandleW(w!("dcomp.dll"))
            .ok()
            .and_then(|module| GetProcAddress(module, s!("DCompositionWaitForCompositorClock")))
            .map(|function| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, WaitClock>(function)
            })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Submission {
    pub frame_id: u64,
    pub source_us: Option<i64>,
    pub submit_us: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum Feedback {
    Displayed {
        submission: Submission,
        display_us: u64,
        present_count: u32,
    },
    Unavailable(&'static str),
}

#[derive(Default)]
struct Pending {
    entries: VecDeque<(u32, Submission)>,
    last_frame: Option<u64>,
}
impl Pending {
    fn insert(&mut self, present: u32, submission: Submission) {
        if self.last_frame.is_some_and(|id| id >= submission.frame_id) {
            return;
        }
        if self.entries.len() == 256 {
            self.entries.pop_front();
        }
        self.entries.push_back((present, submission));
    }
    fn displayed(&mut self, present: u32, display_us: u64) -> Option<Feedback> {
        // Exact IDs handle skipped frames and wrapping counts. An unknown ID
        // must never be assigned to the most recently received network frame.
        let index = self.entries.iter().position(|(id, _)| *id == present)?;
        let (_, submission) = self.entries[index];
        self.entries.drain(..=index);
        if display_us < submission.submit_us {
            return Some(Feedback::Unavailable(
                "display timestamp precedes submission",
            ));
        }
        if self.last_frame.is_some_and(|id| id >= submission.frame_id) {
            return None;
        }
        self.last_frame = Some(submission.frame_id);
        // Repainting an already displayed source image isn't another sample.
        self.entries
            .retain(|(_, s)| s.frame_id > submission.frame_id);
        Some(Feedback::Displayed {
            submission,
            display_us,
            present_count: present,
        })
    }
}

#[derive(Default)]
struct State {
    pending: Pending,
    stopped: bool,
    epoch: u64,
}
type Sink = Arc<dyn Fn(Feedback) + Send + Sync>;
struct Control {
    state: Mutex<State>,
    changed: Condvar,
    sink: Sink,
    stop_event: StopEvent,
}
pub struct Observer {
    control: Arc<Control>,
    swap: IDXGISwapChain1,
}
impl Observer {
    pub fn new(swap: IDXGISwapChain1, origin: Instant, sink: Sink) -> Result<Self> {
        let clock = CaptureClock::new(origin)?;
        let wait_clock = compositor_clock();
        let stop_event = StopEvent(unsafe { CreateEventW(None, true, false, None)? }.0 as usize);
        let control = Arc::new(Control {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            sink,
            stop_event,
        });
        let worker = control.clone();
        let chain = swap.clone();
        std::thread::Builder::new()
            .name("display-feedback".into())
            .spawn(move || {
                let mut misses = 0;
                let mut had_statistics = false;
                loop {
                    let epoch = {
                        let mut state = worker.state.lock().unwrap();
                        while !state.stopped && state.pending.entries.is_empty() {
                            misses = 0;
                            state = worker.changed.wait(state).unwrap();
                        }
                        if state.stopped {
                            break;
                        }
                        state.epoch
                    };
                    // Observe OS refresh signals only while confirmations are
                    // pending. Windows 10 lacks this clock API; DwmFlush provides
                    // the older wait, with the same bounded retry policy below.
                    if let Some(wait) = wait_clock {
                        let stop = HANDLE(worker.stop_event.0 as *mut _);
                        unsafe {
                            wait(1, &stop, INFINITE);
                        }
                    }
                    let mut stats = DXGI_FRAME_STATISTICS::default();
                    let result = unsafe {
                        // Some Hardware Flip Queue drivers only update statistics
                        // after a flush. Request it on stalled feedback, not every
                        // refresh; its return time is never used as the timestamp.
                        if wait_clock.is_none() || misses >= 2 {
                            DwmFlush().and_then(|_| chain.GetFrameStatistics(&mut stats))
                        } else {
                            chain.GetFrameStatistics(&mut stats)
                        }
                    };
                    let mut state = worker.state.lock().unwrap();
                    if state.stopped {
                        break;
                    }
                    if state.epoch != epoch {
                        misses = 0;
                        had_statistics = false;
                        continue;
                    }
                    if had_statistics
                        && result
                            .as_ref()
                            .is_err_and(|e| e.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT)
                    {
                        state.pending.entries.clear();
                        had_statistics = false;
                        misses = 0;
                        (worker.sink)(Feedback::Unavailable("display statistics discontinuity"));
                        continue;
                    }
                    had_statistics |= result.is_ok() && stats.SyncQPCTime > 0;
                    let feedback = if result.is_ok()
                        && stats.SyncQPCTime > 0
                        && stats.PresentRefreshCount == stats.SyncRefreshCount
                    {
                        clock
                            .counter_us(stats.SyncQPCTime)
                            .and_then(|us| u64::try_from(us).ok())
                            .and_then(|us| state.pending.displayed(stats.PresentCount, us))
                    } else {
                        None
                    };
                    if let Some(feedback) = feedback {
                        misses = 0;
                        (worker.sink)(feedback);
                    } else {
                        misses += 1;
                        // Hidden/occluded/disconnected displays may never confirm a
                        // frame, or may return immediately. Bound work and park until
                        // a real new submission; never spin or keep polling at idle.
                        if misses >= 8 {
                            state.pending.entries.clear();
                            (worker.sink)(Feedback::Unavailable("no matching display refresh"));
                        }
                    }
                }
            })?;
        Ok(Self { control, swap })
    }
    pub fn submit(&self, submission: Submission) {
        let present = unsafe { self.swap.GetLastPresentCount() };
        let mut state = self.control.state.lock().unwrap();
        match present {
            Ok(present) => state.pending.insert(present, submission),
            Err(_) => (self.control.sink)(Feedback::Unavailable("present ID unavailable")),
        }
        self.control.changed.notify_one();
    }
    pub fn reset(&self) {
        let mut state = self.control.state.lock().unwrap();
        state.epoch += 1;
        // Keep the last confirmed source ID: resizing and repainting its old
        // pixels must not turn their age into another delivery latency sample.
        state.pending.entries.clear();
        (self.control.sink)(Feedback::Unavailable("display geometry changed"));
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        state.stopped = true;
        unsafe {
            let _ = SetEvent(HANDLE(self.control.stop_event.0 as *mut _));
        }
        self.control.changed.notify_one();
        // The worker owns its COM reference until its outstanding refresh wait
        // returns. Teardown/recreation must not block the rendering thread.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn submission(id: u64) -> Submission {
        Submission {
            frame_id: id,
            source_us: Some(10),
            submit_us: 20,
        }
    }
    #[test]
    fn skips_wrap_and_repaints_cannot_misattribute_a_frame() {
        let mut p = Pending::default();
        p.insert(u32::MAX - 1, submission(1));
        p.insert(u32::MAX, submission(2));
        p.insert(0, submission(3));
        p.insert(1, submission(3));
        assert!(p.displayed(99, 30).is_none());
        let Some(Feedback::Displayed { submission: s, .. }) = p.displayed(0, 30) else {
            panic!()
        };
        assert_eq!(s.frame_id, 3);
        assert!(p.entries.is_empty());
        p.insert(2, submission(3));
        assert!(p.displayed(2, 1000).is_none());
    }
    #[test]
    fn pending_work_is_bounded_and_invalid_times_are_not_zeroed() {
        let mut p = Pending::default();
        for id in 0..500 {
            p.insert(id, submission(u64::from(id)));
        }
        assert_eq!(p.entries.len(), 256);
        assert!(p.displayed(1, 30).is_none());
        assert!(matches!(
            p.displayed(499, 19),
            Some(Feedback::Unavailable(_))
        ));
    }
}
