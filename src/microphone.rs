//! Client-owned microphone lease. No capture before opt-in, no default render
//! fallback at the server, and no audio samples in diagnostic files.
#![allow(dead_code)]
use crate::{
    audio_capture::{Capture, Event},
    audio_codec::{Decoder, Encoder},
    audio_stream::{self, Playback},
    audio_wire::{self, Packet, Queue},
};
use anyhow::{Context, Result, ensure};
use anyremote_probe::demo_transport::Stream as DemoStream;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::{Com::*, Threading::*},
};

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub epoch: u64,
    pub available: bool,
    pub enabled: bool,
    pub received_frames: u64,
    pub peak: u32,
    pub error: Option<String>,
    pub endpoint_info: Option<crate::audio_capture::EndpointInfo>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {
    epoch: u64,
    generation: u64,
    enabled: bool,
}
fn write_json(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= 4096, "Microphone control too large");
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    Ok(())
}
fn read_json<T: serde::de::DeserializeOwned>(reader: &mut impl Read) -> Result<T> {
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(
        (1..=4096).contains(&size),
        "Invalid microphone control length"
    );
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}
struct State {
    epoch: u64,
    enabled: bool,
    capture_open: bool,
    closed: bool,
    published: Option<(u64, bool)>,
    queue: Queue,
    remote: Status,
    error: Option<String>,
    captured_frames: u64,
    capture_info: Option<crate::audio_capture::EndpointInfo>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            epoch: 1,
            enabled: false,
            capture_open: false,
            closed: false,
            published: None,
            queue: Queue::default(),
            remote: Status::default(),
            error: None,
            captured_frames: 0,
            capture_info: None,
        }
    }
}
pub struct Control {
    state: Mutex<State>,
    changed: Arc<Event>,
    work: Condvar,
}
impl Control {
    pub fn new() -> Result<Self> {
        Ok(Self {
            state: Mutex::default(),
            changed: Arc::new(Event::manual()?),
            work: Condvar::new(),
        })
    }
    pub fn toggle(&self) {
        let mut s = self.state.lock().unwrap();
        if s.closed || !s.remote.available {
            return;
        }
        s.epoch = s.epoch.checked_add(1).expect("microphone epoch exhausted");
        s.enabled = !s.enabled;
        s.error = None;
        s.capture_info = None;
        s.queue.clear();
        self.changed.signal();
        self.work.notify_one();
    }
    fn fail(&self, error: String) {
        let mut s = self.state.lock().unwrap();
        s.closed = true;
        s.enabled = false;
        s.queue.clear();
        s.error = Some(error);
        self.changed.signal();
        self.work.notify_all();
    }
    pub fn label(&self) -> &'static str {
        let s = self.state.lock().unwrap();
        if s.closed || s.error.is_some() {
            "Mic: error"
        } else if !s.remote.available {
            "Mic: unavailable"
        } else if s.enabled && (!s.capture_open || s.remote.epoch != s.epoch) {
            "Mic: opening"
        } else if s.enabled
            && s.remote
                .endpoint_info
                .as_ref()
                .is_some_and(|info| info.fallback_reason.is_some())
        {
            "Mic: on (sys)"
        } else if s.enabled {
            "Mic: on"
        } else if s.capture_open || s.remote.enabled {
            "Mic: stopping"
        } else {
            "Mic: off"
        }
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        serde_json::json!({"enabled":s.enabled,"epoch":s.epoch,"capture_open":s.capture_open,"closed":s.closed,"error":s.error,"remote":s.remote,"capture_info":s.capture_info,"captured_frames":s.captured_frames,"queued_frames":s.queue.frames,"dropped_frames":s.queue.dropped})
    }
}
pub struct Session {
    socket: DemoStream,
    stop: Arc<Event>,
    control: Option<Arc<Control>>,
    threads: Vec<JoinHandle<()>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(c) = &self.control {
            c.fail("connection closed".into());
        }
        let _ = self.socket.shutdown();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
struct Com;
impl Com {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

pub enum Source {
    Device(Option<String>),
    ProcessLoopback(u32),
}
impl Source {
    fn open(&self) -> Result<Capture> {
        match self {
            Self::Device(id) => Capture::microphone(id.as_deref()),
            Self::ProcessLoopback(pid) => Capture::start(*pid),
        }
    }
}
pub fn send(
    mut stream: DemoStream,
    control: Arc<Control>,
    source: Source,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<Session> {
    stream.set_timeouts(Duration::from_millis(500))?;
    stream.set_read_timeout(None)?;
    let stop = Arc::new(Event::manual()?);
    let mut session = Session {
        socket: stream.control_handle(),
        stop,
        control: Some(control.clone()),
        threads: vec![],
    };
    let (mut reader, mut writer) = stream.split();
    let c = control.clone();
    let n = notify.clone();
    let socket = session.socket.control_handle();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            loop {
                let status: Status = read_json(&mut reader)?;
                let mut s = c.state.lock().unwrap();
                ensure!(
                    status.epoch <= s.epoch,
                    "Microphone acknowledgement from future epoch"
                );
                if status.epoch >= s.remote.epoch {
                    if !status.available && s.enabled {
                        s.enabled = false;
                        s.epoch += 1;
                        c.changed.signal();
                    }
                    s.remote = status;
                }
                drop(s);
                n();
            }
        })();
        c.fail(format!("Microphone link: {:#}", result.unwrap_err()));
        n();
        let _ = socket.shutdown();
    }));
    let c = control.clone();
    let n = notify.clone();
    let socket = session.socket.control_handle();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let _com = Com::new()?;
            loop {
                let (epoch, enabled) = {
                    let s = c.state.lock().unwrap();
                    if s.closed {
                        return Ok(());
                    }
                    unsafe {
                        ResetEvent(c.changed.handle())?;
                    }
                    (s.epoch, s.enabled)
                };
                if !enabled {
                    {
                        let mut s = c.state.lock().unwrap();
                        if s.epoch == epoch {
                            s.published = Some((epoch, false));
                            s.capture_open = false;
                            c.work.notify_one();
                        }
                    }
                    n();
                    ensure!(
                        unsafe { WaitForSingleObject(c.changed.handle(), INFINITE) }
                            == WAIT_OBJECT_0,
                        "Microphone control wait failed"
                    );
                    continue;
                }
                let capture = source.open();
                let outcome = match capture {
                    Ok(capture) => {
                        {
                            let mut s = c.state.lock().unwrap();
                            if s.epoch != epoch || s.closed {
                                continue;
                            }
                            s.capture_open = true;
                            s.capture_info = capture.endpoint_info.clone();
                            s.published = Some((epoch, true));
                            s.queue.clear();
                            c.work.notify_one();
                        }
                        n();
                        let mut first_frame = 0;
                        let result = capture.run_until(c.changed.handle(), |packet| {
                            let mut s = c.state.lock().unwrap();
                            if s.epoch != epoch || !s.enabled || s.closed {
                                return Ok(());
                            }
                            let mut offset = 0u64;
                            for pcm in packet.pcm.chunks(audio_wire::MAX_PACKET_FRAMES * 4) {
                                let frames = pcm.len() / 4;
                                s.queue.push(Packet {
                                    first_frame,
                                    qpc_100ns: packet.qpc_100ns + offset * 10_000_000 / 48000,
                                    flags: if offset == 0 {
                                        packet.flags
                                    } else {
                                        packet.flags & !1
                                    },
                                    pcm: pcm.to_vec(),
                                });
                                first_frame += frames as u64;
                                offset += frames as u64;
                                s.captured_frames += frames as u64;
                            }
                            c.work.notify_one();
                            Ok(())
                        });
                        drop(capture);
                        result
                    }
                    Err(e) => Err(e),
                };
                let mut s = c.state.lock().unwrap();
                s.capture_open = false;
                if let Err(e) = outcome
                    && s.epoch == epoch
                {
                    s.error = Some(format!("{e:#}"));
                    s.enabled = false;
                    s.epoch += 1;
                    s.queue.clear();
                }
                drop(s);
                n();
            }
        })();
        if let Err(e) = result {
            c.fail(format!("{e:#}"));
            n();
            let _ = socket.shutdown();
        }
    }));
    let c = control;
    let n = notify;
    let socket = session.socket.control_handle();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut generation = 0;
            let mut epoch = 0;
            let mut enabled = false;
            let mut next = None;
            let mut encoder = Encoder::new(audio_wire::Profile::Opus5)?;
            loop {
                let (reset, packet) = {
                    let mut s = c.state.lock().unwrap();
                    loop {
                        if s.closed {
                            return Ok(());
                        }
                        if let Some((e, on)) = s.published.take() {
                            if e == s.epoch {
                                break (Some((e, on)), None);
                            }
                        }
                        if s.epoch == epoch && s.enabled && enabled {
                            if let Some(packet) = s.queue.pop() {
                                break (None, Some(packet));
                            }
                        }
                        s = c.work.wait(s).unwrap();
                    }
                };
                let discontinuity = packet
                    .as_ref()
                    .is_some_and(|p| next.is_some_and(|v| v != p.first_frame) || p.flags & 1 != 0);
                if let Some((e, on)) = reset {
                    epoch = e;
                    enabled = on;
                }
                if reset.is_some() || discontinuity {
                    generation += 1;
                    encoder = Encoder::new(audio_wire::Profile::Opus5)?;
                    next = None;
                    writer.write_all(&[1])?;
                    write_json(
                        &mut writer,
                        &Reset {
                            epoch,
                            generation,
                            enabled,
                        },
                    )?;
                }
                if let Some(packet) = packet {
                    next = Some(packet.first_frame + packet.frames() as u64);
                    for encoded in encoder.push(packet, generation)? {
                        writer.write_all(&[2])?;
                        audio_wire::write(&mut writer, &audio_wire::Message::Data(encoded))?;
                    }
                }
            }
        })();
        if let Err(e) = result {
            c.fail(format!("Microphone send: {e:#}"));
            n();
            let _ = socket.shutdown();
        }
    }));
    Ok(session)
}

#[derive(Default)]
struct IngressGate {
    current: Option<(u64, u64, bool)>,
    next: Option<u64>,
}
impl IngressGate {
    fn reset(&mut self, reset: &Reset, available: bool) -> Result<()> {
        ensure!(
            reset.epoch > 0
                && reset.generation > 0
                && self
                    .current
                    .is_none_or(|(epoch, generation, enabled)| reset.epoch >= epoch
                        && reset.generation > generation
                        && (reset.epoch != epoch || reset.enabled == enabled)),
            "Stale or inconsistent microphone control"
        );
        ensure!(
            !reset.enabled || available,
            "Microphone endpoint unavailable"
        );
        self.current = Some((reset.epoch, reset.generation, reset.enabled));
        self.next = None;
        Ok(())
    }
    fn data(&mut self, encoded: &audio_wire::Encoded) -> Result<()> {
        let (_, generation, enabled) = self.current.context("Microphone data before control")?;
        ensure!(enabled, "Microphone data while disabled");
        ensure!(
            encoded.generation == generation && self.next.is_none_or(|v| v == encoded.first_frame),
            "Stale or discontinuous microphone samples"
        );
        self.next = Some(
            encoded
                .first_frame
                .checked_add(encoded.frames as u64)
                .context("Microphone sequence overflow")?,
        );
        Ok(())
    }
}

/// Server-selected ingress endpoint. None advertises unavailability; it never
/// substitutes the server's speakers. The lease ends with the visual session.
pub fn receive(mut stream: DemoStream, endpoint: Option<String>) -> Result<Session> {
    stream.set_read_timeout(None)?;
    stream.set_timeouts(Duration::from_millis(500))?;
    stream.set_read_timeout(None)?;
    let stop = Arc::new(Event::manual()?);
    let changed = Arc::new(Event::new()?);
    let playback = Arc::new(Playback::default());
    playback.reset_ingress(false);
    let mut session = Session {
        socket: stream.control_handle(),
        stop: stop.clone(),
        control: None,
        threads: vec![],
    };
    let (mut reader, mut writer) = stream.split();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    if let Some(endpoint) = endpoint {
        let p = playback.clone();
        let s = stop.clone();
        let w = changed.clone();
        let socket = session.socket.control_handle();
        session.threads.push(thread::spawn(move || {
            let activated = std::sync::atomic::AtomicBool::new(false);
            let result = audio_stream::render(
                &p,
                &s,
                &w,
                &|| {
                    activated.store(true, std::sync::atomic::Ordering::Release);
                    let _ = ready_tx.try_send(Ok(()));
                },
                Some(&endpoint),
            );
            if let Err(e) = result {
                if activated.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = socket.shutdown();
                } else {
                    let _ = ready_tx.try_send(Err(format!("{e:#}")));
                }
                s.signal();
            }
        }));
    } else {
        let _ = ready_tx.send(Err("No virtual microphone configured".into()));
    }
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let readiness = ready_rx
                .recv_timeout(Duration::from_secs(10))
                .context("Microphone endpoint activation deadline")?;
            let mut status = Status {
                available: readiness.is_ok(),
                error: readiness.err(),
                endpoint_info: playback.endpoint_info(),
                ..Default::default()
            };
            write_json(&mut writer, &status)?;
            let mut gate = IngressGate::default();
            let mut decoder = Decoder::new(audio_wire::Profile::Opus5)?;
            let mut notified = 0;
            loop {
                let mut tag = [0];
                reader.read_exact(&mut tag)?;
                match tag[0] {
                    1 => {
                        let reset: Reset = read_json(&mut reader)?;
                        gate.reset(&reset, status.available)?;
                        decoder = Decoder::new(audio_wire::Profile::Opus5)?;
                        playback.reset_ingress(reset.enabled);
                        changed.signal();
                        status.epoch = reset.epoch;
                        status.enabled = reset.enabled;
                        status.peak = 0;
                        write_json(&mut writer, &status)?;
                    }
                    2 => {
                        let audio_wire::Message::Data(encoded) = audio_wire::read(&mut reader)?
                        else {
                            anyhow::bail!("Unexpected microphone audio message")
                        };
                        gate.data(&encoded)?;
                        let packet = decoder.decode(encoded)?;
                        status.received_frames += packet.frames() as u64;
                        status.peak = packet
                            .pcm
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|v| i16::from_le_bytes(*v).unsigned_abs() as u32)
                            .max()
                            .unwrap_or(0);
                        playback.push_ingress(packet);
                        changed.signal();
                        if status.received_frames - notified >= 48000 {
                            notified = status.received_frames;
                            write_json(&mut writer, &status)?;
                        }
                    }
                    _ => anyhow::bail!("Invalid microphone message"),
                }
            }
        })();
        let _ = result;
        playback.reset_ingress(false);
        stop.signal();
        changed.signal();
        let _ = writer.shutdown();
    }));
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn data(generation: u64, first_frame: u64) -> audio_wire::Encoded {
        audio_wire::Encoded {
            generation,
            first_frame,
            qpc_100ns: 0,
            flags: 0,
            frames: 240,
            data: vec![0],
        }
    }
    #[test]
    fn ingress_rejects_unleased_stale_and_out_of_order_audio() {
        let mut g = IngressGate::default();
        assert!(g.data(&data(1, 0)).is_err());
        assert!(
            g.reset(
                &Reset {
                    epoch: 1,
                    generation: 1,
                    enabled: true
                },
                false
            )
            .is_err()
        );
        g.reset(
            &Reset {
                epoch: 1,
                generation: 1,
                enabled: true,
            },
            true,
        )
        .unwrap();
        g.data(&data(1, 0)).unwrap();
        assert!(g.data(&data(1, 0)).is_err());
        assert!(g.data(&data(2, 240)).is_err());
        g.data(&data(1, 240)).unwrap();
        assert!(
            g.reset(
                &Reset {
                    epoch: 1,
                    generation: 2,
                    enabled: false
                },
                true
            )
            .is_err()
        );
        g.reset(
            &Reset {
                epoch: 2,
                generation: 2,
                enabled: false,
            },
            true,
        )
        .unwrap();
        assert!(g.data(&data(2, 0)).is_err());
        assert!(
            g.reset(
                &Reset {
                    epoch: 1,
                    generation: 3,
                    enabled: true
                },
                true
            )
            .is_err()
        );
        g.reset(
            &Reset {
                epoch: 3,
                generation: 3,
                enabled: true,
            },
            true,
        )
        .unwrap();
        assert!(g.data(&data(1, 480)).is_err());
        g.data(&data(3, 0)).unwrap();
    }
    #[test]
    fn microphone_defaults_off_and_failure_revokes_capture() {
        let c = Control::new().unwrap();
        c.toggle();
        assert!(!c.state.lock().unwrap().enabled);
        c.state.lock().unwrap().remote.available = true;
        c.toggle();
        assert!(c.state.lock().unwrap().enabled);
        c.fail("disconnected".into());
        c.toggle();
        assert!(!c.state.lock().unwrap().enabled);
        assert!(c.state.lock().unwrap().closed);
    }
    #[test]
    fn bounded_control_rejects_oversized_and_unknown_fields() {
        assert!(read_json::<Status>(&mut &4097u32.to_le_bytes()[..]).is_err());
        let mut bytes = vec![];
        write_json(
            &mut bytes,
            &serde_json::json!({"epoch":1,"generation":1,"enabled":true,"device":"speaker"}),
        )
        .unwrap();
        assert!(read_json::<Reset>(&mut bytes.as_slice()).is_err());
    }
}
