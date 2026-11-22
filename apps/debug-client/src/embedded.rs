//! In-process desktop adapter to the Windows session client. A dedicated GUI thread owns input and
//! presentation. The Media Foundation decoder runs on a separate MTA worker.
use crate::{
    client,
    network::{Events, Incoming},
};
use anyhow::{Result, anyhow, ensure};
use anyremote_session::{AppInfo, WindowInfo};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

#[derive(Debug)]
pub struct EmbeddedDirectory {
    pub session_id: Option<u64>,
    pub connection_id: Option<u64>,
    pub connected: bool,
    pub remote_allowed: bool,
    pub apps: Vec<AppInfo>,
    pub windows: Vec<WindowInfo>,
    pub mapped_window: Option<u64>,
}

/// Callbacks run synchronously on the viewer thread. Return promptly, and
/// never wait for a request or destroy the client from inside a callback.
#[derive(Debug)]
pub enum EmbeddedEvent {
    Directory(EmbeddedDirectory),
    Reply {
        id: u64,
        result: Result<(), String>,
    },
    /// Borrowed HWND, valid only during this callback, before showing its APP.
    Presenting {
        app_id: u64,
        hwnd: isize,
    },
    Disconnected(String),
    Stopped(Option<String>),
}

#[derive(Debug, Clone, Copy)]
pub enum EmbeddedIntent {
    Open(u64),
    Close(u64),
}

pub(crate) struct Startup {
    pub ready: mpsc::SyncSender<Events>,
    pub stop: Arc<AtomicBool>,
}

pub struct EmbeddedClient {
    events: Events,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl EmbeddedClient {
    /// Wait for local viewer initialization. Authentication and remote
    /// directory discovery complete asynchronously through the observer.
    pub fn start(
        address: SocketAddr,
        identity: PathBuf,
        software: bool,
        observer: impl Fn(EmbeddedEvent) + Send + 'static,
    ) -> Result<Self> {
        let (ready, initialized) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let startup = Startup {
            ready,
            stop: stop.clone(),
        };
        let worker = thread::Builder::new()
            .name("desktop-mapped-viewer".into())
            .spawn(move || {
                let observer = std::rc::Rc::new(observer);
                let result =
                    client::embedded(address, identity, software, startup, observer.clone());
                observer(EmbeddedEvent::Stopped(
                    result.as_ref().err().map(|e| format!("{e:#}")),
                ));
                result
            })?;
        match initialized.recv() {
            Ok(events) => Ok(Self {
                events,
                stop,
                worker: Some(worker),
            }),
            Err(_) => Err(worker
                .join()
                .map_err(|_| anyhow!("viewer initialization panicked"))?
                .err()
                .unwrap_or_else(|| anyhow!("viewer stopped during initialization"))),
        }
    }

    /// Queue an intent for this authenticated connection. Its terminal Reply
    /// reports attach/detach confirmation or a specific failure.
    pub fn select(&self, id: u64, connection_id: u64, intent: EmbeddedIntent) -> Result<()> {
        ensure!(id != 0, "request id must be nonzero");
        self.events
            .sender
            .try_send(Incoming::Select {
                id,
                connection_id,
                intent,
            })
            .map_err(|_| anyhow!("viewer command queue is full or closed"))?;
        (self.events.wake)();
        Ok(())
    }
}

impl Drop for EmbeddedClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        (self.events.wake)();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
