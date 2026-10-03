//! Lifetime of one connection's optional remote TSF input service.
use anyhow::{Result, ensure};
use anyremote_ime_bridge::{
    bridge::Bridge,
    model::{Context, Operation},
};
use std::{path::Path, sync::Arc, thread::JoinHandle};
use windows::Win32::{Foundation::*, System::Threading::*};
pub struct RemoteIme {
    bridge: Bridge,
    stop: HANDLE,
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
        let stop_value = stop.0 as usize;
        let notice_value = bridge.notice().0 as usize;
        let worker = std::thread::Builder::new()
            .name("ime-context-events".into())
            .spawn(move || unsafe {
                let handles = [HANDLE(stop_value as *mut _), HANDLE(notice_value as *mut _)];
                while WaitForMultipleObjects(&handles, false, INFINITE)
                    == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
                {
                    notify();
                }
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(stop);
                }
                return Err(error.into());
            }
        };
        let mut this = Self {
            bridge,
            stop,
            worker: Some(worker),
            context: None,
        };
        this.refresh();
        Ok(this)
    }
    pub fn refresh(&mut self) {
        self.context = Some(match self.bridge.invoke(Operation::Snapshot) {
            Ok(reply) if reply.accepted => reply.context,
            Ok(reply) => Context {
                detail: reply.detail,
                ..Default::default()
            },
            Err(error) => Context {
                detail: format!("IME unavailable: {error:#}"),
                ..Default::default()
            },
        });
    }
    pub fn apply(&mut self, op: Operation) -> Result<()> {
        let reply = self.bridge.invoke(op)?;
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
        }
    }
}
