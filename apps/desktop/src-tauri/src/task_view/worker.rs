//! Keep winvd's thread-local COM cache on one process-lifetime apartment.
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0},
    System::{
        Com::{
            COINIT_MULTITHREADED, COWAIT_DISPATCH_CALLS, COWAIT_DISPATCH_WINDOW_MESSAGES,
            CoCancelCall, CoDisableCallCancellation, CoEnableCallCancellation, CoInitializeEx,
            CoUninitialize, CoWaitForMultipleHandles,
        },
        Threading::{CreateEventW, GetThreadId, SetEvent, WaitForSingleObject},
    },
};

type Job = Box<dyn FnOnce() + Send>;

pub(super) struct Permit {
    deadline: Instant,
    cancelled: AtomicBool,
}

impl Permit {
    /// Recheck after any preparatory RPC, immediately before a Shell mutation.
    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            Err("任务视图操作已超时。".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
pub(super) struct Worker(OnceLock<Result<Apartment, String>>);

struct Apartment {
    jobs: Option<mpsc::SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
    active: Arc<Mutex<Option<Arc<Permit>>>>,
}

impl Apartment {
    fn start() -> Result<Self, String> {
        let (sender, jobs) = mpsc::sync_channel::<Job>(1);
        let thread = thread::Builder::new()
            .name("task-view-shell".into())
            .spawn(move || {
                // SAFETY: this new worker owns its apartment and cancellation
                // scope. Release them before the OS tears down the thread.
                unsafe {
                    if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                        return;
                    }
                    if CoEnableCallCancellation(None).is_ok() {
                        for job in jobs {
                            job();
                        }
                        let _ = CoDisableCallCancellation(None);
                    }
                    CoUninitialize();
                }
            })
            .map_err(|e| format!("无法启动任务视图线程：{e}"))?;
        Ok(Self {
            jobs: Some(sender),
            thread: Some(thread),
            active: Arc::default(),
        })
    }

    fn cancel_call(&self) {
        if let Some(thread) = &self.thread {
            // SAFETY: handle is borrowed from the live worker; zero requests
            // cancellation without waiting for an unresponsive Explorer.
            unsafe {
                let _ = CoCancelCall(GetThreadId(HANDLE(thread.as_raw_handle())), 0);
            }
        }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Ok(active) = self.active.lock()
            && let Some(request) = &*active
        {
            request.cancelled.store(true, Ordering::Release);
            self.cancel_call();
        }
        if let Some(thread) = self.thread.take() {
            // SAFETY: this is a borrowed native thread handle. Normally dropping
            // the last sender exits the worker immediately. Never hang shutdown
            // on a Shell server that failed to process a cancellation request.
            if unsafe { WaitForSingleObject(HANDLE(thread.as_raw_handle()), 500) } == WAIT_OBJECT_0
            {
                let _ = thread.join();
            }
        }
    }
}

impl Worker {
    pub(super) fn call<T: Send + 'static>(
        &self,
        deadline: Instant,
        action: impl FnOnce(&Permit) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let worker = self
            .0
            .get_or_init(Apartment::start)
            .as_ref()
            .map_err(Clone::clone)?;
        let permit = Arc::new(Permit {
            deadline,
            cancelled: AtomicBool::new(false),
        });
        permit.check()?;
        // SAFETY: create an unnamed private event and transfer sole ownership
        // of its handle into OwnedHandle. Both sides keep it alive across waits.
        let event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| format!("无法等待任务视图：{e}"))?;
        // SAFETY: CreateEventW transferred its non-null handle to this caller.
        let done = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) });
        let (tx, result) = mpsc::sync_channel(1);
        let mut active = worker
            .active
            .lock()
            .map_err(|_| "任务视图线程状态不可用。")?;
        if active.is_some() {
            return Err("任务视图仍在等待 Explorer。".into());
        }
        *active = Some(permit.clone());
        let job = {
            let (request, event, active) = (permit.clone(), done.clone(), worker.active.clone());
            Box::new(move || {
                let answer = catch_unwind(AssertUnwindSafe(|| {
                    request.check()?;
                    action(&request)
                }))
                .unwrap_or_else(|_| Err("任务视图操作异常终止。".into()));
                if let Ok(mut slot) = active.lock() {
                    *slot = None;
                }
                let _ = tx.send(answer);
                // SAFETY: event is held by this job until SetEvent returns.
                unsafe {
                    let _ = SetEvent(HANDLE(event.as_raw_handle()));
                }
            })
        };
        if worker
            .jobs
            .as_ref()
            .expect("live apartment")
            .try_send(job)
            .is_err()
        {
            *active = None;
            return Err("任务视图线程已停止。".into());
        }
        drop(active);
        let millis = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: the calling viewer STA remains available for synchronous COM
        // calls and window messages while waiting for the worker or its exit.
        let waited = unsafe {
            CoWaitForMultipleHandles(
                (COWAIT_DISPATCH_CALLS | COWAIT_DISPATCH_WINDOW_MESSAGES).0 as u32,
                millis,
                &[
                    HANDLE(done.as_raw_handle()),
                    HANDLE(
                        worker
                            .thread
                            .as_ref()
                            .expect("live apartment")
                            .as_raw_handle(),
                    ),
                ],
            )
        };
        if let Ok(answer) = result.try_recv() {
            return answer;
        }
        let active = worker
            .active
            .lock()
            .map_err(|_| "任务视图线程状态不可用。")?;
        permit.cancelled.store(true, Ordering::Release);
        if active.as_ref().is_some_and(|p| Arc::ptr_eq(p, &permit)) {
            worker.cancel_call();
        }
        if waited == Ok(1) {
            Err("任务视图线程已停止。".into())
        } else {
            Err("任务视图未在期限内响应。".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::windows::io::AsHandle, time::Duration};
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    struct Sta;
    impl Sta {
        fn new() -> Self {
            // SAFETY: the test worker owns and balances its own COM apartment.
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            }
            Self
        }
    }
    impl Drop for Sta {
        fn drop(&mut self) {
            // SAFETY: matched with the successful initialization on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    #[test]
    fn private_calls_share_one_apartment_and_shutdown_joins_it() {
        let _sta = Sta::new();
        let worker = Worker::default();
        assert!(worker.0.get().is_none());
        let first = worker
            .call(deadline(), |_| Ok(thread::current().id()))
            .unwrap();
        assert_ne!(first, thread::current().id());
        for _ in 0..6 {
            assert_eq!(
                worker
                    .call(deadline(), |_| Ok(thread::current().id()))
                    .unwrap(),
                first
            );
        }
        let handle = worker
            .0
            .get()
            .unwrap()
            .as_ref()
            .unwrap()
            .thread
            .as_ref()
            .unwrap()
            .as_handle()
            .try_clone_to_owned()
            .unwrap();
        drop(worker);
        assert_eq!(
            // SAFETY: the duplicate handle remains valid after dropping the owner.
            unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn timed_out_request_cannot_dispatch_a_queued_switch_after_the_gui_returns() {
        let _sta = Sta::new();
        let worker = Worker::default();
        let (release, resume) = mpsc::sync_channel(1);
        let (finished, effect) = mpsc::sync_channel(1);
        worker.call(deadline(), |_| Ok(())).unwrap();
        let timed_out = worker.call(Instant::now() + Duration::from_millis(150), move |permit| {
            resume.recv_timeout(Duration::from_secs(3)).unwrap();
            let allowed = permit.check();
            finished.send(allowed.is_ok()).unwrap();
            allowed
        });
        assert!(timed_out.is_err());
        assert!(worker.call(deadline(), |_| Ok(())).is_err());
        release.send(()).unwrap();
        assert!(!effect.recv_timeout(Duration::from_secs(3)).unwrap());
    }

    #[test]
    fn failed_callback_releases_the_slot_without_replaying_the_operation() {
        let _sta = Sta::new();
        let worker = Worker::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let failed = worker.call(deadline(), move |_| -> Result<(), String> {
            count.fetch_add(1, Ordering::Relaxed);
            panic!("simulated Shell callback failure");
        });
        assert!(failed.is_err());
        assert!(worker.call(deadline(), |_| Ok(())).is_ok());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
