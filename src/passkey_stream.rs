//! One WebAuthn lease per visual connection. Cancellation IDs belong to this
//! connection; responses from cancelled operations never reach a later request.
#![allow(dead_code)]
use crate::{
    audio_capture::Event,
    passkey::{self, Request},
    passkey_pipe::Pipe,
};
use anyhow::{Result, ensure};
use anyremote_probe::demo_transport::Stream as DemoStream;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::System::Threading::{INFINITE, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::GUID;
struct Pending {
    id: i32,
    cancel: Arc<Event>,
    cancelled: bool,
}
#[derive(Default)]
struct State {
    closed: bool,
    active: Option<Pending>,
}
pub(crate) fn watch_cancellation(id: GUID, cancel: &Event, done: &Event) {
    cancellation_loop(cancel, done, || passkey::cancel(&id));
}
fn cancellation_loop(cancel: &Event, done: &Event, cancel_native: impl Fn()) {
    unsafe {
        let wait = WaitForMultipleObjects(&[done.handle(), cancel.handle()], false, INFINITE);
        if wait.0 != WAIT_OBJECT_0.0 + 1 {
            return;
        }
        loop {
            cancel_native();
            // WebAuthNCancelCurrentOperation has no effect before the native
            // operation starts, and Windows exposes no start acknowledgement.
            // Retry only after cancellation to close that race; normal requests
            // and all media paths remain entirely event driven.
            if WaitForSingleObject(done.handle(), 10) == WAIT_OBJECT_0 {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[test]
    fn cancellation_before_native_start_is_retried_and_completion_stops_it() {
        let cancel = Event::manual().unwrap();
        let done = Event::manual().unwrap();
        let attempts = AtomicUsize::new(0);
        cancel.signal();
        cancellation_loop(&cancel, &done, || {
            // Simulate the OS ignoring cancellation before invocation begins.
            if attempts.fetch_add(1, Ordering::SeqCst) == 1 {
                done.signal();
            }
        });
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        // A completed operation never calls cancellation again.
        cancellation_loop(&cancel, &done, || panic!("Already completed"));
    }
}
pub struct Session {
    socket: DemoStream,
    stop: Arc<Event>,
    state: Arc<Mutex<State>>,
    workers: Vec<JoinHandle<()>>,
}
fn close(state: &Mutex<State>) {
    let mut s = state.lock().unwrap();
    s.closed = true;
    if let Some(p) = &mut s.active {
        p.cancelled = true;
        p.cancel.signal();
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        close(&self.state);
        self.stop.signal();
        let _ = self.socket.shutdown();
        for t in self.workers.drain(..) {
            let _ = t.join();
        }
    }
}
fn session(mut socket: DemoStream) -> Result<(Session, DemoStream)> {
    socket.set_timeouts(Duration::from_secs(5))?;
    socket.set_read_timeout(None)?;
    Ok((
        Session {
            socket: socket.control_handle(),
            stop: Arc::new(Event::manual()?),
            state: Arc::default(),
            workers: vec![],
        },
        socket,
    ))
}
pub fn host(socket: DemoStream) -> Result<Session> {
    let (mut session, socket) = session(socket)?;
    let mut pipe = Pipe::create(session.stop.clone())?;
    let stop = session.stop.clone();
    let control = session.socket.control_handle();
    session.workers.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            pipe.accept()?;
            passkey::write(&mut pipe, &json!({"kind":"attached"}))?;
            let (mut network_reader, mut network_writer) = socket.split();
            let mut pipe_writer = pipe.clone();
            let s = stop.clone();
            let c = control.control_handle();
            let responses = thread::spawn(move || {
                let result = (|| -> Result<()> {
                    loop {
                        let value: Value = passkey::read(&mut network_reader)?;
                        passkey::write(&mut pipe_writer, &value)?;
                    }
                })();
                let _ = result;
                s.signal();
                let _ = c.shutdown();
            });
            let result = (|| -> Result<()> {
                loop {
                    let request: Request = passkey::read(&mut pipe)?;
                    passkey::write(&mut network_writer, &request)?;
                }
            })();
            stop.signal();
            let _ = control.shutdown();
            let _ = responses.join();
            result
        })();
        let _ = result;
        stop.signal();
        let _ = control.shutdown();
    }));
    Ok(session)
}
pub fn client(
    socket: DemoStream,
    hwnd: usize,
    capabilities_only: bool,
    notify: Arc<dyn Fn(&str, i32) + Send + Sync>,
) -> Result<Session> {
    let (mut session, socket) = session(socket)?;
    let state = session.state.clone();
    let control = session.socket.control_handle();
    session.workers.push(thread::spawn(move || {
        let (mut reader, writer) = socket.split();
        let writer = Arc::new(Mutex::new(writer));
        let mut jobs: Vec<JoinHandle<()>> = vec![];
        let result = (|| -> Result<()> {
            let mut seen = HashSet::new();
            loop {
                let request: Request = passkey::read(&mut reader)?;
                notify(&request.kind, request.id);
                if request.kind == "cancel" {
                    let mut s = state.lock().unwrap();
                    if let Some(p) = &mut s.active
                        && p.id == request.id
                    {
                        p.cancelled = true;
                        p.cancel.signal();
                    }
                    continue;
                }
                ensure!(
                    seen.len() < 4096 && seen.insert(request.id),
                    "Reused or excessive Passkey request IDs"
                );
                jobs.retain_mut(|job| !job.is_finished());
                if request.kind == "uvpaa" {
                    let result = match passkey::available() {
                        Ok(v) => json!({"id":request.id,"isUvpaa":v}),
                        Err(_) => json!({"id":request.id,"isUvpaa":false}),
                    };
                    passkey::write(&mut *writer.lock().unwrap(), &result)?;
                    notify("capabilities_complete", request.id);
                    continue;
                }
                let prepared = match passkey::Prepared::new(&request) {
                    Ok(p) => p,
                    Err(e) => {
                        passkey::write(
                            &mut *writer.lock().unwrap(),
                            &passkey::error(request.id, "NotSupportedError", &format!("{e:#}")),
                        )?;
                        continue;
                    }
                };
                if capabilities_only {
                    passkey::write(
                        &mut *writer.lock().unwrap(),
                        &passkey::error(
                            request.id,
                            "NotAllowedError",
                            "Authentication is disabled in this unattended probe",
                        ),
                    )?;
                    continue;
                }
                let mut s = state.lock().unwrap();
                ensure!(!s.closed, "Passkey session closed");
                if s.active.is_some() {
                    drop(s);
                    passkey::write(
                        &mut *writer.lock().unwrap(),
                        &passkey::error(
                            request.id,
                            "InvalidStateError",
                            "Another authentication is in progress",
                        ),
                    )?;
                    continue;
                }
                let cancellation = passkey::cancellation_id()?;
                let cancel = Arc::new(Event::manual()?);
                let done = Arc::new(Event::manual()?);
                s.active = Some(Pending {
                    id: request.id,
                    cancel: cancel.clone(),
                    cancelled: false,
                });
                drop(s);
                let shared = state.clone();
                let out = writer.clone();
                let c = control.control_handle();
                let event = notify.clone();
                jobs.push(thread::spawn(move || {
                    let answer = {
                        let s = shared.lock().unwrap();
                        if s.closed || s.active.as_ref().is_none_or(|p| p.cancelled) {
                            drop(s);
                            shared.lock().unwrap().active = None;
                            return;
                        }
                        drop(s);
                        let finished = done.clone();
                        let canceller = thread::spawn(move || {
                            watch_cancellation(cancellation, &cancel, &finished)
                        });
                        event("native_start", request.id);
                        let result = passkey::invoke(prepared, hwnd, cancellation);
                        done.signal();
                        let _ = canceller.join();
                        event("native_complete", request.id);
                        result
                    };
                    let mut s = shared.lock().unwrap();
                    if let Some(p) = &s.active
                        && p.id == request.id
                        && !p.cancelled
                        && !s.closed
                    {
                        let value = match answer {
                            Ok(value) => json!({"id":request.id,"response":value}),
                            Err(e) => {
                                passkey::error(request.id, "NotAllowedError", &format!("{e:#}"))
                            }
                        };
                        if passkey::write(&mut *out.lock().unwrap(), &value).is_err() {
                            s.closed = true;
                            let _ = c.shutdown();
                        }
                    }
                    s.active = None;
                }));
            }
        })();
        let _ = result;
        close(&state);
        let _ = control.shutdown();
        for job in jobs {
            let _ = job.join();
        }
    }));
    Ok(session)
}
