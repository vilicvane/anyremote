//! An authenticated auxiliary stream. Clipboard reads/writes happen only after
//! a client command; file work never runs on the UI or video thread.
use crate::{
    clipboard_exchange::Clipboard,
    data_transfer::{self as wire, Bundle, Reply, Request},
    demo_transport::Stream,
};
use anyhow::Result;
use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub enum Command {
    SendClipboard,
    GetClipboard,
    Files(Vec<PathBuf>),
}
#[derive(Clone, Serialize)]
pub struct Status {
    pub busy: bool,
    pub bytes: u64,
    pub detail: String,
    pub closed: bool,
}
struct State {
    status: Status,
    next: Option<Command>,
}
pub struct Controller {
    state: Mutex<State>,
    ready: Condvar,
    cancel: AtomicBool,
}
impl Default for Controller {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                status: Status {
                    busy: false,
                    bytes: 0,
                    detail: "Clipboard exchange disabled".into(),
                    closed: true,
                },
                next: None,
            }),
            ready: Condvar::new(),
            cancel: AtomicBool::new(false),
        }
    }
}
impl Controller {
    pub fn status(&self) -> Status {
        self.state.lock().unwrap().status.clone()
    }
    pub fn submit(&self, command: Command) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.status.closed || s.status.busy {
            return false;
        }
        self.cancel.store(false, Ordering::Release);
        s.status.busy = true;
        s.status.bytes = 0;
        s.status.detail = "Transferring".into();
        s.next = Some(command);
        self.ready.notify_one();
        true
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
    fn stop(&self, detail: String) {
        let mut s = self.state.lock().unwrap();
        s.status.closed = true;
        s.status.busy = false;
        s.status.detail = detail;
        s.next = None;
        self.ready.notify_all();
    }
    fn next(&self) -> Option<Command> {
        let mut s = self.state.lock().unwrap();
        loop {
            if s.status.closed {
                return None;
            }
            if let Some(c) = s.next.take() {
                return Some(c);
            }
            s = self.ready.wait(s).unwrap();
        }
    }
}
pub struct Session {
    stream: Stream,
    controller: Option<Arc<Controller>>,
    worker: Option<JoinHandle<()>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(c) = &self.controller {
            c.stop("Exchange disconnected".into());
        }
        let _ = self.stream.shutdown();
        if let Some(t) = self.worker.take() {
            let _ = t.join();
        }
    }
}
fn directory() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA unavailable"))?,
    )
    .join("AnyRemoteLab")
    .join("Received"))
}
fn reply(bundle: Option<Bundle>, clipboard: &Clipboard) -> Result<Reply> {
    match bundle {
        None => Ok(Reply {
            ok: false,
            cancelled: true,
            detail: "Transfer cancelled; partial files removed".into(),
        }),
        Some(b) => {
            if let Err(e) = clipboard.write(&b) {
                return Ok(Reply {
                    ok: false,
                    cancelled: false,
                    detail: format!("Received, but clipboard publication failed: {e:#}"),
                });
            }
            Ok(Reply {
                ok: true,
                cancelled: false,
                detail: match b {
                    Bundle::Text(s) => format!("Clipboard text received ({} UTF-8 bytes)", s.len()),
                    Bundle::Files(p) => format!(
                        "{} files received; paste them in the destination APP",
                        p.len()
                    ),
                },
            })
        }
    }
}
pub fn host(mut stream: Stream) -> Result<Session> {
    stream.set_priority(-10)?;
    stream.set_read_timeout(None)?;
    let control = stream.control_handle();
    let worker = thread::Builder::new()
        .name("clipboard-host".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let clipboard = Clipboard::new()?;
                let path = directory()?;
                let cancel = AtomicBool::new(false);
                loop {
                    stream.set_read_timeout(None)?;
                    let request: Request = wire::read_json(&mut stream)?;
                    stream.set_timeouts(Duration::from_secs(30))?;
                    match request {
                        Request::Push => {
                            let b = wire::receive(&mut stream, &path, &cancel, &mut |_| {})?;
                            let result = reply(b, &clipboard)?;
                            wire::write_json(&mut stream, &result)?;
                        }
                        Request::Pull => {
                            let b = match clipboard.read().and_then(|b| {
                                wire::validate_bundle(&b)?;
                                Ok(b)
                            }) {
                                Ok(b) => b,
                                Err(e) => {
                                    wire::write_json(
                                        &mut stream,
                                        &Reply {
                                            ok: false,
                                            cancelled: false,
                                            detail: format!("Remote clipboard: {e:#}"),
                                        },
                                    )?;
                                    continue;
                                }
                            };
                            wire::write_json(
                                &mut stream,
                                &Reply {
                                    ok: true,
                                    cancelled: false,
                                    detail: "Clipboard available".into(),
                                },
                            )?;
                            let _ = wire::send(&mut stream, &b, &cancel, &mut |_| {})?;
                            let _: Reply = wire::read_json(&mut stream)?;
                        }
                    }
                }
            })();
            let _ = result;
            let _ = stream.shutdown();
        })?;
    Ok(Session {
        stream: control,
        controller: None,
        worker: Some(worker),
    })
}
pub fn client(
    mut stream: Stream,
    controller: Arc<Controller>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<Session> {
    stream.set_priority(-10)?;
    stream.set_timeouts(Duration::from_secs(30))?;
    let control = stream.control_handle();
    let c = controller.clone();
    {
        let mut s = c.state.lock().unwrap();
        s.status.closed = false;
        s.status.detail = "Clipboard exchange ready".into();
    }
    notify();
    let worker = thread::Builder::new()
        .name("clipboard-client".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let clipboard = Clipboard::new()?;
                let path = directory()?;
                while let Some(command) = c.next() {
                    let mut progress = |bytes| {
                        c.state.lock().unwrap().status.bytes = bytes;
                        notify();
                    };
                    let result = match command {
                        Command::GetClipboard => {
                            wire::write_json(&mut stream, &Request::Pull)?;
                            let ready: Reply = wire::read_json(&mut stream)?;
                            if ready.ok {
                                let b =
                                    wire::receive(&mut stream, &path, &c.cancel, &mut progress)?;
                                let r = reply(b, &clipboard)?;
                                wire::write_json(&mut stream, &r)?;
                                r
                            } else {
                                ready
                            }
                        }
                        command => {
                            // Local clipboard/export failure is recoverable before sending a request.
                            let b = match command {
                                Command::SendClipboard => clipboard.read(),
                                Command::Files(paths) => Ok(Bundle::Files(paths)),
                                _ => unreachable!(),
                            };
                            let b = match b.and_then(|b| {
                                wire::validate_bundle(&b)?;
                                Ok(b)
                            }) {
                                Ok(b) => b,
                                Err(e) => {
                                    let mut s = c.state.lock().unwrap();
                                    s.status.busy = false;
                                    s.status.detail = format!("{e:#}");
                                    drop(s);
                                    notify();
                                    continue;
                                }
                            };
                            wire::write_json(&mut stream, &Request::Push)?;
                            let _ = wire::send(&mut stream, &b, &c.cancel, &mut progress)?;
                            wire::read_json::<Reply>(&mut stream)?
                        }
                    };
                    {
                        let mut s = c.state.lock().unwrap();
                        s.status.busy = false;
                        s.status.detail = result.detail;
                    }
                    notify();
                }
                Ok(())
            })();
            c.stop(match result {
                Ok(()) => "Exchange disconnected".into(),
                Err(e) => format!("Exchange stopped: {e:#}"),
            });
            let _ = stream.shutdown();
            notify();
        })?;
    Ok(Session {
        stream: control,
        controller: Some(controller),
        worker: Some(worker),
    })
}
