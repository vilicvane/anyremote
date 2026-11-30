use super::*;
use anyhow::{Context, Result, ensure};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_FAILED},
    System::Threading::{CreateEventW, SetEvent},
    UI::WindowsAndMessaging::*,
};

pub(super) struct Signal(OwnedHandle);

impl Signal {
    pub(super) fn new() -> Result<Self> {
        // SAFETY: an unnamed auto-reset event owned until the last callback exits.
        let event = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: CreateEventW returned a new handle and ownership is transferred once.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(event.0) }))
    }

    pub(super) fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    pub(super) fn notify(&self) {
        // SAFETY: callers retain the event while signaling it.
        let _ = unsafe { SetEvent(self.handle()) };
    }
}

pub(super) struct Binding {
    pub(super) spec: DragVisualSpec,
    closed: AtomicBool,
    latest: Mutex<Option<Frame>>,
    pub(super) detached: Mutex<Option<anyremote_session::drag_feedback::Packet>>,
}

impl Binding {
    pub(super) fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn take_frame(&self) -> Option<Frame> {
        self.latest.lock().unwrap().take()
    }
}

#[derive(Clone, Default)]
struct Request {
    selected: Option<Arc<Binding>>,
    stop: bool,
}

struct Shared {
    request: Mutex<Request>,
    signal: Arc<Signal>,
}

/// One worker per media process. Native opening, frame pooling and destruction
/// all run in its MTA. A stalled optional capture cannot spawn a replacement.
pub(crate) struct VisualWorker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl VisualWorker {
    pub(crate) fn start(device: Arc<Device>, wake: (u32, u32)) -> Result<Self> {
        Self::launch(wake, move |shared| run(shared, device, wake))
    }

    fn launch(
        wake: (u32, u32),
        work: impl FnOnce(&Shared) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            request: Mutex::default(),
            signal: Arc::new(Signal::new()?),
        });
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("drag-visual-capture".into())
            .spawn(move || {
                if let Err(error) = work(&worker) {
                    crate::diagnostic!("drag visual worker stopped: {error:#}");
                }
                let mut request = worker.request.lock().unwrap();
                request.stop = true;
                if let Some(binding) = request.selected.take() {
                    binding.closed.store(true, Ordering::Release);
                }
                drop(request);
                native::wake_thread(wake.0, wake.1);
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub(super) fn subscribe(&self, spec: DragVisualSpec) -> Subscription {
        let mut request = self.shared.request.lock().unwrap();
        let binding = Arc::new(Binding {
            spec,
            closed: AtomicBool::new(request.stop),
            latest: Mutex::default(),
            detached: Mutex::default(),
        });
        if !request.stop {
            request.selected = Some(Arc::clone(&binding));
        }
        drop(request);
        self.shared.signal.notify();
        Subscription {
            binding,
            shared: Arc::clone(&self.shared),
        }
    }

    pub(crate) fn shutdown(&mut self) -> Result<()> {
        self.stop();
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("drag visual worker panicked"))?;
        }
        Ok(())
    }

    fn stop(&self) {
        let mut request = self.shared.request.lock().unwrap();
        request.stop = true;
        request.selected = None;
        drop(request);
        self.shared.signal.notify();
    }
}

impl Drop for VisualWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct Subscription {
    pub(super) binding: Arc<Binding>,
    shared: Arc<Shared>,
}

impl Subscription {
    pub(super) fn revoke(&self) {
        self.binding.closed.store(true, Ordering::Release);
        let mut request = self.shared.request.lock().unwrap();
        if request
            .selected
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &self.binding))
        {
            request.selected = None;
            drop(request);
            self.shared.signal.notify();
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.revoke();
    }
}

fn run(shared: &Shared, device: Arc<Device>, wake: (u32, u32)) -> Result<()> {
    let _apartment = native::Apartment::new()?;
    let _pixels = native::PhysicalPixels::new()?;
    let mut current: Option<Arc<Binding>> = None;
    let mut capture: Option<Capture> = None;
    loop {
        let request = shared.request.lock().unwrap().clone();
        if request.stop {
            return Ok(());
        }
        if let Some(binding) = &current {
            if !request
                .selected
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(s, binding))
            {
                current = None;
                drop(capture.take());
                // Another press or shutdown may have arrived during native close.
                continue;
            }
        } else if let Some(binding) = request.selected {
            if binding.spec.detached.is_some() {
                let software = device.kind() == anyremote_windows_graphics::DeviceKind::Warp;
                super::process::supervise(&binding, &shared.signal, wake, software, || {
                    let req = shared.request.lock().unwrap();
                    !req.stop
                        && req
                            .selected
                            .as_ref()
                            .is_some_and(|b| Arc::ptr_eq(b, &binding))
                })?;
                binding.closed.store(true, Ordering::Release);
                native::wake_thread(wake.0, wake.1);
                current = Some(binding);
                continue;
            }
            if !binding.closed() && binding.spec.bounds().is_some() {
                let signal = Arc::clone(&shared.signal);
                match Capture::start_with_device(
                    device.clone(),
                    Target::Window(binding.spec.hwnd()),
                    Options::default(),
                    move || signal.notify(),
                ) {
                    Ok(source) => capture = Some(source),
                    Err(error) => crate::diagnostic!("drag visual capture unavailable: {error}"),
                }
            }
            if capture.is_none() {
                binding.closed.store(true, Ordering::Release);
                native::wake_thread(wake.0, wake.1);
            }
            current = Some(binding);
            continue;
        }
        if let (Some(binding), Some(source)) = (&current, &mut capture) {
            let received = source.try_frame();
            match received {
                Ok(Some(frame)) if binding.spec.detached.is_none() && !binding.closed() => {
                    // Release the superseded GPU image outside the shared lock.
                    let previous = binding.latest.lock().unwrap().replace(frame);
                    drop(previous);
                    native::wake_thread(wake.0, wake.1);
                }
                Ok(_) => {}
                Err(error) => {
                    binding.closed.store(true, Ordering::Release);
                    native::wake_thread(wake.0, wake.1);
                    if !source.is_closed() {
                        crate::diagnostic!("retiring drag visual capture: {error}");
                    }
                    drop(capture.take());
                }
            }
        }
        // SAFETY: the optional WGC session owns this thread's message queue.
        // The event also wakes it when a request changes before the queue exists.
        unsafe {
            let mut msg = MSG::default();
            for _ in 0..64 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                ensure!(msg.message != WM_QUIT, "drag visual message loop ended");
                DispatchMessageW(&msg);
            }
            let result = MsgWaitForMultipleObjectsEx(
                Some(&[shared.signal.handle()]),
                u32::MAX,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            if result == WAIT_FAILED {
                return Err(windows::core::Error::from_thread()).context("wait for drag visual");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    use windows::Win32::System::Threading::GetCurrentThreadId;

    #[test]
    fn a_blocked_optional_capture_does_not_hold_the_scene_or_reuse_an_old_press() {
        // Gate the optional worker at a known point without starting WGC.
        let (entered, waiting) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        // SAFETY: querying the calling thread's ID requires no external handles.
        let thread = unsafe { GetCurrentThreadId() };
        let mut worker = VisualWorker::launch((thread, WM_APP), move |_| {
            entered.send(()).unwrap();
            resumed.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let spec = DragVisualSpec {
            detached: None,
            press: 11,
            hwnd: 1,
            pid: 2,
            thread_id: 3,
        };
        let old = worker.subscribe(spec);
        let old_binding = old.binding.clone();
        let next = worker.subscribe(DragVisualSpec { press: 12, ..spec });
        drop(old);
        assert!(old_binding.closed());
        assert!(!next.binding.closed());
        assert!(
            worker
                .shared
                .request
                .lock()
                .unwrap()
                .selected
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &next.binding))
        );
        let current = next.binding.clone();
        drop(next);
        assert!(current.closed());
        assert!(worker.shared.request.lock().unwrap().selected.is_none());
        resume.send(()).unwrap();
        worker.shutdown().unwrap();
    }
}
