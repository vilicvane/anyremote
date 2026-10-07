//! Native Windows WebAuthn channels share the authenticated visual connection.
//! Channel IDs are never reused; pending replies belong to one exact request.
#![allow(dead_code)]
use crate::{audio_capture::Event, passkey, passkey_stream, rdpewa};
use anyhow::{Context, Result, ensure};
use anyremote_probe::demo_transport::Stream as DemoStream;
use anyremote_virtual_channel::{Pipe, Stop, session_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::Win32::Networking::WindowsWebServices::WebAuthNGetApiVersionNumber;
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wire {
    Open {
        channel: u64,
    },
    Request {
        channel: u64,
        serial: u64,
        data: String,
    },
    Response {
        channel: u64,
        serial: u64,
        data: String,
    },
    Close {
        channel: u64,
    },
}
#[derive(Default)]
struct Channels {
    serials: HashMap<u64, u64>,
    newest: u64,
}
impl Channels {
    fn open(&mut self, channel: u64) -> Result<()> {
        ensure!(
            channel > self.newest && self.serials.len() < 16,
            "Reused or excessive native channels"
        );
        self.newest = channel;
        self.serials.insert(channel, 0);
        Ok(())
    }
    fn request(&mut self, channel: u64, serial: u64) -> Result<()> {
        let previous = self
            .serials
            .get_mut(&channel)
            .context("Request on an unopened native channel")?;
        ensure!(
            previous.checked_add(1) == Some(serial),
            "Replayed or reordered native request"
        );
        *previous = serial;
        Ok(())
    }
    fn close(&mut self, channel: u64) -> Result<()> {
        ensure!(
            self.serials.remove(&channel).is_some(),
            "Closing unknown native channel"
        );
        Ok(())
    }
}
struct Active {
    channel: u64,
    serial: u64,
    remote_id: Option<[u8; 16]>,
    cancel: Arc<Event>,
    cancelled: bool,
}
#[derive(Default)]
struct State {
    closed: bool,
    active: Option<Active>,
}
fn close(state: &Mutex<State>) {
    let mut s = state.lock().unwrap();
    s.closed = true;
    if let Some(a) = &mut s.active {
        a.cancelled = true;
        a.cancel.signal();
    }
}
pub struct Session {
    socket: DemoStream,
    stop: Arc<Stop>,
    state: Arc<Mutex<State>>,
    jobs: Vec<JoinHandle<()>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        close(&self.state);
        self.stop.signal();
        let _ = self.socket.shutdown();
        for job in self.jobs.drain(..) {
            let _ = job.join();
        }
    }
}
fn session(mut socket: DemoStream) -> Result<(Session, DemoStream)> {
    socket.set_timeouts(Duration::from_secs(5))?;
    socket.set_read_timeout(None)?;
    Ok((
        Session {
            socket: socket.control_handle(),
            stop: Stop::new()?,
            state: Arc::default(),
            jobs: vec![],
        },
        socket,
    ))
}
fn write_response(pipe: &Pipe, bytes: &[u8]) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= rdpewa::MAX_PACKET,
        "Invalid native response length"
    );
    // Dynamic WTS reads expose CHANNEL_PDU_HEADER on each 1600-byte fragment.
    let count = bytes.len().div_ceil(1600);
    for (i, chunk) in bytes.chunks(1600).enumerate() {
        let flags = if i == 0 { 1u32 } else { 0 } | if i + 1 == count { 2 } else { 0 };
        let mut pdu = (bytes.len() as u32).to_le_bytes().to_vec();
        pdu.extend(flags.to_le_bytes());
        pdu.extend(chunk);
        pipe.write_message(&pdu)?;
    }
    Ok(())
}
struct Route {
    pipe: Pipe,
    pending: Option<u64>,
}
pub fn host(socket: DemoStream) -> Result<Session> {
    let (mut session, socket) = session(socket)?;
    let sid = session_id()?;
    let first = Pipe::create(sid, true, session.stop.clone())?;
    let routes: Arc<Mutex<HashMap<u64, Route>>> = Arc::default();
    let (mut reader, writer) = socket.split();
    let writer = Arc::new(Mutex::new(writer));
    let response_routes = routes.clone();
    let stop = session.stop.clone();
    let control = session.socket.control_handle();
    session.jobs.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            loop {
                let Wire::Response {
                    channel,
                    serial,
                    data,
                } = passkey::read(&mut reader)?
                else {
                    anyhow::bail!("Unexpected native response");
                };
                let bytes = rdpewa::unpack(&data)?;
                let pipe = {
                    let mut map = response_routes.lock().unwrap();
                    map.get_mut(&channel).and_then(|r| {
                        if r.pending == Some(serial) {
                            r.pending = None;
                            Some(r.pipe.clone())
                        } else {
                            None
                        }
                    })
                };
                // A response for a closed channel is discarded, never re-routed.
                if let Some(pipe) = pipe {
                    let _ = write_response(&pipe, &bytes);
                }
            }
        })();
        if let Err(e) = result {
            eprintln!("WebAuthn response channel stopped: {e:#}");
        }
        stop.signal();
        let _ = control.shutdown();
    }));
    let stop = session.stop.clone();
    let control = session.socket.control_handle();
    session.jobs.push(thread::spawn(move || {
        let mut workers: Vec<JoinHandle<()>> = vec![];
        let result = (|| -> Result<()> {
            let mut next = first;
            for channel in 1..=u64::MAX {
                let accepted = next.accept();
                let pipe = next;
                next = Pipe::create(sid, false, stop.clone())?;
                if let Err(e) = accepted {
                    use windows::Win32::Foundation::{
                        ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
                    };
                    // WTS can abandon a cancellation/metadata channel before
                    // ConnectNamedPipe observes it. Retire that instance only.
                    if [ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, ERROR_BROKEN_PIPE]
                        .iter()
                        .any(|code| e.code() == code.to_hresult())
                    {
                        continue;
                    }
                    return Err(e.into());
                }
                workers.retain_mut(|w| !w.is_finished());
                if routes.lock().unwrap().len() >= 16 {
                    drop(pipe);
                    continue;
                }
                routes.lock().unwrap().insert(
                    channel,
                    Route {
                        pipe: pipe.clone(),
                        pending: None,
                    },
                );
                passkey::write(&mut *writer.lock().unwrap(), &Wire::Open { channel })?;
                let routes = routes.clone();
                let writer = writer.clone();
                workers.push(thread::spawn(move || {
                    let result = (|| -> Result<()> {
                        for serial in 1..=u64::MAX {
                            let bytes = pipe.read_message()?;
                            ensure!(
                                bytes.len() <= rdpewa::MAX_PACKET,
                                "Oversized native request"
                            );
                            {
                                let mut map = routes.lock().unwrap();
                                let entry = map.get_mut(&channel).context("Channel closed")?;
                                ensure!(
                                    entry.pending.is_none(),
                                    "Overlapping requests on a native channel"
                                );
                                entry.pending = Some(serial);
                            }
                            passkey::write(
                                &mut *writer.lock().unwrap(),
                                &Wire::Request {
                                    channel,
                                    serial,
                                    data: rdpewa::pack(&bytes),
                                },
                            )?;
                        }
                        Ok(())
                    })();
                    if let Err(e) = result {
                        eprintln!("WebAuthn local channel {channel} stopped: {e:#}");
                    }
                    // Publish Close before another accepted channel can reuse
                    // this capacity slot. Open and Close share one wire order.
                    let mut writer = writer.lock().unwrap();
                    routes.lock().unwrap().remove(&channel);
                    let _ = passkey::write(&mut *writer, &Wire::Close { channel });
                }));
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!("WebAuthn listener stopped: {e:#}");
        }
        stop.signal();
        let _ = control.shutdown();
        for w in workers {
            let _ = w.join();
        }
    }));
    Ok(session)
}
fn reply(writer: &Mutex<DemoStream>, channel: u64, serial: u64, bytes: Vec<u8>) -> Result<()> {
    passkey::write(
        &mut *writer.lock().unwrap(),
        &Wire::Response {
            channel,
            serial,
            data: rdpewa::pack(&bytes),
        },
    )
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
    session.jobs.push(thread::spawn(move || {
        let (mut reader, writer) = socket.split();
        let writer = Arc::new(Mutex::new(writer));
        let mut workers: Vec<JoinHandle<()>> = vec![];
        let mut channels = Channels::default();
        let result = (|| -> Result<()> {
            loop {
                let wire: Wire = passkey::read(&mut reader)?;
                let (channel, serial, data) = match wire {
                    Wire::Open { channel } => {
                        channels.open(channel)?;
                        continue;
                    }
                    Wire::Request {
                        channel,
                        serial,
                        data,
                    } => (channel, serial, data),
                    Wire::Close { channel } => {
                        channels.close(channel)?;
                        let mut s = state.lock().unwrap();
                        if let Some(a) = &mut s.active {
                            if a.channel == channel {
                                a.cancelled = true;
                                a.cancel.signal();
                            }
                        }
                        continue;
                    }
                    _ => anyhow::bail!("Unexpected native request"),
                };
                channels.request(channel, serial)?;
                let request = rdpewa::unpack(&data).and_then(|b| rdpewa::Request::parse(&b));
                let request = match request {
                    Ok(v) => v,
                    Err(e) => {
                        notify("native_packet_rejected", channel as i32);
                        reply(&writer, channel, serial, rdpewa::error(&e))?;
                        continue;
                    }
                };
                notify(
                    &format!("system_command_{}", request.command),
                    channel as i32,
                );
                match request.command {
                    6 => {
                        let response = match passkey::available() {
                            Ok(v) => rdpewa::result(0, &(v as u32).to_le_bytes()),
                            Err(e) => rdpewa::error(&e),
                        };
                        reply(&writer, channel, serial, response)?;
                        notify("system_capabilities_complete", channel as i32);
                        continue;
                    }
                    8 => {
                        reply(
                            &writer,
                            channel,
                            serial,
                            rdpewa::result(
                                0,
                                &unsafe { WebAuthNGetApiVersionNumber() }
                                    .min(3)
                                    .to_le_bytes(),
                            ),
                        )?;
                        continue;
                    }
                    7 => {
                        let mut s = state.lock().unwrap();
                        if let Some(a) = &mut s.active {
                            if a.remote_id == request.cancellation {
                                a.cancelled = true;
                                a.cancel.signal();
                            }
                        }
                        drop(s);
                        reply(&writer, channel, serial, rdpewa::result(0, &[]))?;
                        notify("system_cancel", channel as i32);
                        continue;
                    }
                    5 => {}
                    _ => {
                        reply(
                            &writer,
                            channel,
                            serial,
                            rdpewa::result(rdpewa::NOT_SUPPORTED, &[]),
                        )?;
                        continue;
                    }
                }
                let prepared = match request.prepare() {
                    Ok(v) => v,
                    Err(e) => {
                        notify(&format!("system_prepare_rejected: {e}"), channel as i32);
                        reply(&writer, channel, serial, rdpewa::error(&e))?;
                        continue;
                    }
                };
                // Scalars only: never log challenges, identities, credential
                // IDs or signed data from an authentication request.
                if let Some(n) = &prepared.native {
                    // Capability presence alone does not mean that Windows will
                    // offer a provider. Preserve enough policy/session evidence
                    // to distinguish a local selector from nested RDP forwarding.
                    let algorithms: Vec<i64> = prepared.options["pubKeyCredParams"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .take(64)
                        .filter_map(|parameter| parameter["alg"].as_i64())
                        .collect();
                    let resident = match prepared.options["authenticatorSelection"]["residentKey"].as_str() {
                        Some("required") => "required",
                        Some("preferred") => "preferred",
                        Some("discouraged") => "discouraged",
                        _ => "unspecified",
                    };
                    notify(
                        &format!(
                            "system_native_options kind={} attachment={} uv={} resident={} algorithms={:?} cred_protect={:?} api={}",
                            prepared.kind,
                            n.attachment,
                            n.verification,
                            resident,
                            algorithms,
                            n.cred_protect,
                            unsafe { WebAuthNGetApiVersionNumber() }
                        ),
                        channel as i32,
                    );
                    notify(
                        &format!("system_native_session {}", passkey::session_route()),
                        channel as i32,
                    );
                }
                if capabilities_only {
                    reply(&writer, channel, serial, rdpewa::result(0x800704ec, &[]))?;
                    notify("system_authentication_guard", channel as i32);
                    continue;
                }
                workers.retain_mut(|w| !w.is_finished());
                let mut s = state.lock().unwrap();
                ensure!(!s.closed, "Authentication connection closed");
                if s.active.is_some() {
                    drop(s);
                    reply(&writer, channel, serial, rdpewa::result(0x800700aa, &[]))?;
                    continue;
                }
                let cancellation = passkey::cancellation_id()?;
                let cancel = Arc::new(Event::manual()?);
                let done = Arc::new(Event::manual()?);
                s.active = Some(Active {
                    channel,
                    serial,
                    remote_id: request.cancellation,
                    cancel: cancel.clone(),
                    cancelled: false,
                });
                drop(s);
                let state = state.clone();
                let writer = writer.clone();
                let control = control.control_handle();
                let notify = notify.clone();
                workers.push(thread::spawn(move || {
                    let finished = done.clone();
                    let canceller = thread::spawn(move || {
                        passkey_stream::watch_cancellation(cancellation, &cancel, &finished)
                    });
                    let create = prepared.kind == "create";
                    notify("system_native_start", channel as i32);
                    let response = passkey::invoke(prepared, hwnd, cancellation)
                        .and_then(|v| rdpewa::auth_response(create, &v));
                    if let Err(e) = &response {
                        let code = e
                            .chain()
                            .find_map(|e| e.downcast_ref::<windows::core::Error>())
                            .map(|e| e.code().0 as u32)
                            .unwrap_or(rdpewa::NOT_SUPPORTED);
                        notify(
                            &format!("system_native_error hresult=0x{code:08X}"),
                            channel as i32,
                        );
                    }
                    done.signal();
                    let _ = canceller.join();
                    let mut s = state.lock().unwrap();
                    if !s.closed
                        && s.active
                            .as_ref()
                            .is_some_and(|a| a.channel == channel && a.serial == serial)
                    {
                        let bytes = if s.active.as_ref().is_some_and(|a| a.cancelled) {
                            rdpewa::result(rdpewa::CANCELLED, &[])
                        } else {
                            match response {
                                Ok(b) => b,
                                Err(e) => rdpewa::error(&e),
                            }
                        };
                        if reply(&writer, channel, serial, bytes).is_err() {
                            s.closed = true;
                            let _ = control.shutdown();
                        }
                        s.active = None;
                    }
                    notify("system_native_complete", channel as i32);
                }));
            }
        })();
        if let Err(e) = result {
            notify(&format!("system_channel_stopped: {e:#}"), 0);
        }
        close(&state);
        let _ = control.shutdown();
        for w in workers {
            let _ = w.join();
        }
    }));
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_channels_cannot_accept_late_requests_or_be_reused() {
        let mut channels = Channels::default();
        assert!(channels.open(0).is_err());
        channels.open(1).unwrap();
        channels.request(1, 1).unwrap();
        assert!(channels.request(1, 1).is_err());
        assert!(channels.request(1, 3).is_err());
        channels.request(1, 2).unwrap();
        channels.close(1).unwrap();
        assert!(channels.request(1, 3).is_err());
        assert!(channels.open(1).is_err());
        for channel in 2..=17 {
            channels.open(channel).unwrap();
        }
        assert!(channels.open(18).is_err());
        channels.close(2).unwrap();
        channels.open(18).unwrap();
    }
    #[test]
    fn session_shutdown_signals_active_authentication_cancellation() {
        let cancel = Arc::new(Event::manual().unwrap());
        let state = Mutex::new(State {
            closed: false,
            active: Some(Active {
                channel: 7,
                serial: 1,
                remote_id: Some([4; 16]),
                cancel: cancel.clone(),
                cancelled: false,
            }),
        });
        close(&state);
        let s = state.lock().unwrap();
        assert!(s.closed && s.active.as_ref().unwrap().cancelled);
        assert_eq!(
            unsafe { windows::Win32::System::Threading::WaitForSingleObject(cancel.handle(), 0) },
            windows::Win32::Foundation::WAIT_OBJECT_0
        );
    }
}
