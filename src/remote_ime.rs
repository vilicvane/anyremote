//! Lifetime of one connection's optional remote TSF input service.
use anyhow::{Result, ensure};
use anyremote_ime_bridge::{
    bridge::Bridge,
    model::{Context, Operation},
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
};
use windows::Win32::{
    Foundation::*,
    System::Threading::*,
    UI::WindowsAndMessaging::{
        GA_ROOTOWNER, GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible,
    },
};
pub struct RemoteIme {
    hwnd: HWND,
    bridge: Bridge,
    stop: HANDLE,
    request: HANDLE,
    revision: Arc<AtomicU64>,
    completed: Arc<Mutex<Option<(u64, Context)>>>,
    worker: Option<JoinHandle<()>>,
    pub context: Option<Context>,
}
impl RemoteIme {
    pub fn attach(
        hwnd: HWND,
        pid: u32,
        path: &Path,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let bridge = Bridge::attach(hwnd, pid, path)?;
        let stop = unsafe { CreateEventW(None, true, false, None)? };
        let request = match unsafe { CreateEventW(None, false, false, None) } {
            Ok(event) => event,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(stop);
                }
                return Err(error.into());
            }
        };
        let stop_value = stop.0 as usize;
        let request_value = request.0 as usize;
        let notice_value = bridge.notice().0 as usize;
        let reader = bridge.snapshot_reader();
        let revision = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(Mutex::new(None));
        let worker_revision = revision.clone();
        let worker_completed = completed.clone();
        let worker = std::thread::Builder::new()
            .name("ime-context-events".into())
            .spawn(move || unsafe {
                let stop = HANDLE(stop_value as *mut _);
                let handles = [
                    stop,
                    HANDLE(notice_value as *mut _),
                    HANDLE(request_value as *mut _),
                ];
                loop {
                    let event = WaitForMultipleObjects(&handles, false, INFINITE);
                    if event != WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
                        && event != WAIT_EVENT(WAIT_OBJECT_0.0 + 2)
                    {
                        break;
                    }
                    let revision = worker_revision.load(Ordering::Acquire);
                    let context = match reader.read(stop) {
                        Ok(reply) if reply.accepted => reply.context,
                        Ok(reply) => Context {
                            detail: reply.detail,
                            ..Default::default()
                        },
                        Err(error) => Context {
                            detail: format!("IME unavailable: {error:#}"),
                            ..Default::default()
                        },
                    };
                    if WaitForSingleObject(stop, 0) == WAIT_OBJECT_0 {
                        break;
                    }
                    *worker_completed.lock().unwrap() = Some((revision, context));
                    notify();
                }
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(stop);
                    let _ = CloseHandle(request);
                }
                return Err(error.into());
            }
        };
        let mut this = Self {
            hwnd,
            bridge,
            stop,
            request,
            revision,
            completed,
            worker: Some(worker),
            context: None,
        };
        this.refresh(true);
        Ok(this)
    }
    pub fn refresh(&mut self, request: bool) {
        // Chromium can retain a TSF context while minimized or inactive without
        // granting its asynchronous edit locks. Do not block normal window/input
        // work on a snapshot that cannot currently describe an editable target.
        // Window/focus events trigger the next refresh; no polling is needed.
        let unavailable = unsafe {
            if IsIconic(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() {
                Some("remote APP is minimized or hidden")
            } else if GetAncestor(GetForegroundWindow(), GA_ROOTOWNER)
                != GetAncestor(self.hwnd, GA_ROOTOWNER)
            {
                Some("remote APP does not own keyboard focus")
            } else {
                None
            }
        };
        if let Some(detail) = unavailable {
            self.revision.fetch_add(1, Ordering::AcqRel);
            self.completed.lock().unwrap().take();
            // Keep ownership until a terminal reply confirms cleanup. Hiding
            // editable metadata must not forget a composition that we still own.
            self.context = Some(Context {
                epoch: self.context.as_ref().map_or(0, |c| c.epoch),
                composition: self.context.as_ref().and_then(|c| c.composition),
                detail: detail.into(),
                ..Default::default()
            });
            return;
        }
        if let Some((revision, context)) = self.completed.lock().unwrap().take()
            && revision == self.revision.load(Ordering::Acquire)
        {
            self.context = Some(context);
        }
        // Completion only publishes the result. It must not schedule another
        // snapshot, which would create a continuous read loop on an idle APP.
        if request {
            self.revision.fetch_add(1, Ordering::AcqRel);
            unsafe {
                let _ = SetEvent(self.request);
            }
        }
    }
    pub fn apply(&mut self, op: Operation) -> Result<()> {
        self.revision.fetch_add(1, Ordering::AcqRel);
        let result = self.bridge.invoke(op);
        self.revision.fetch_add(1, Ordering::AcqRel);
        let reply = result?;
        self.context = Some(reply.context);
        ensure!(reply.accepted, "{}", reply.detail);
        Ok(())
    }
    pub fn cancel(&mut self) -> Result<()> {
        if let Some(id) = self.context.as_ref().and_then(|c| c.composition) {
            self.apply(Operation::Abort { composition: id })?;
        }
        Ok(())
    }
}
impl Drop for RemoteIme {
    fn drop(&mut self) {
        let _ = self.cancel();
        unsafe {
            let _ = SetEvent(self.stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop);
            let _ = CloseHandle(self.request);
        }
    }
}
