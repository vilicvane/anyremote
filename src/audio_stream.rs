//! PCM transport and WASAPI rendering have independent workers from video.
#![allow(dead_code)]
use crate::{
    audio_capture::{self, Capture, Event},
    audio_wire::{self, Message, Packet, Queue},
    hyperv_socket::HyperVStream,
};
use anyhow::{Context, Result, ensure};
use std::{
    io::Read,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::Win32::{
    Foundation::WAIT_OBJECT_0,
    Media::Audio::*,
    System::{Com::*, Threading::*},
};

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

#[derive(Default)]
struct OutState {
    ready: Option<Message>,
    queue: Queue,
    end: Option<String>,
}
#[derive(Default)]
struct Outbox {
    state: Mutex<OutState>,
    changed: Condvar,
}
impl Outbox {
    fn finish(&self, error: String) {
        self.state.lock().unwrap().end = Some(error);
        self.changed.notify_all();
    }
    fn take(&self) -> Message {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some(r) = s.ready.take() {
                return r;
            }
            if let Some(end) = s.end.take() {
                s.queue.clear();
                return Message::End(end);
            }
            if let Some(p) = s.queue.pop() {
                return Message::Pcm(p);
            }
            s = self.changed.wait(s).unwrap();
        }
    }
}
pub struct Session {
    control: HyperVStream,
    stop: Arc<Event>,
    outbox: Option<Arc<Outbox>>,
    changed: Option<Arc<Event>>,
    threads: Vec<JoinHandle<()>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(q) = &self.outbox {
            q.finish("Visual session closed".into());
        }
        if let Some(e) = &self.changed {
            e.signal();
        }
        let _ = self.control.shutdown();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
pub fn host(mut stream: HyperVStream, pid: u32, hwnd: u64) -> Result<Session> {
    // This is a stalled peer deadline, not a pacing interval. Never keep old
    // audio queued behind a slow consumer for the socket's default five seconds.
    stream.set_timeouts(Duration::from_millis(500))?;
    stream.set_read_timeout(None)?;
    let stop = Arc::new(Event::manual()?);
    let outbox = Arc::new(Outbox::default());
    let mut session = Session {
        control: stream.control_handle(),
        stop: stop.clone(),
        outbox: Some(outbox.clone()),
        changed: None,
        threads: vec![],
    };
    let q = outbox.clone();
    let done = stop.clone();
    let (mut peer, mut stream) = stream.split();
    let peer_stop = stop.clone();
    session.threads.push(thread::spawn(move || {
        // No further client payload is defined. EOF or unexpected bytes both
        // revoke this channel, including when the source is completely silent.
        let _ = peer.read(&mut [0]);
        peer_stop.signal();
    }));
    session.threads.push(thread::spawn(move || {
        loop {
            let message = q.take();
            if audio_wire::write(&mut stream, &message).is_err()
                || matches!(message, Message::End(_))
            {
                break;
            }
        }
        done.signal();
        let _ = stream.shutdown();
    }));
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let _com = Com::new()?;
            let capture = Capture::start(pid)?;
            outbox.state.lock().unwrap().ready = Some(Message::Ready(audio_wire::Ready {
                pid,
                hwnd,
                rate: audio_wire::RATE,
                channels: 2,
                bits: 16,
            }));
            outbox.changed.notify_one();
            let mut first_frame = 0;
            capture.run_until(stop.handle(), |p| {
                // Split an unusually large engine packet into bounded wire packets.
                let mut offset = 0u64;
                for bytes in p.pcm.chunks(audio_wire::MAX_PACKET_FRAMES * 4) {
                    let frames = bytes.len() / 4;
                    outbox.state.lock().unwrap().queue.push(Packet {
                        first_frame,
                        qpc_100ns: p
                            .qpc_100ns
                            .saturating_add(offset * 10_000_000 / u64::from(audio_wire::RATE)),
                        flags: if offset == 0 {
                            p.flags
                        } else {
                            p.flags & !(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)
                        },
                        pcm: bytes.to_vec(),
                    });
                    first_frame += frames as u64;
                    offset += frames as u64;
                    outbox.changed.notify_one();
                }
                Ok(())
            })
        })();
        outbox.finish(match result {
            Ok(()) => "Audio source stopped".into(),
            Err(e) => format!("{e:#}"),
        });
    }));
    Ok(session)
}

#[derive(Default)]
struct PlaybackState {
    queue: Queue,
    muted: bool,
    epoch: u64,
    received: u64,
    rendered: u64,
    discontinuities: u64,
    source: Option<(u32, u64)>,
    message: String,
    terminal: bool,
}
#[derive(Default)]
pub struct Playback {
    state: Mutex<PlaybackState>,
    changed: Mutex<Option<Arc<Event>>>,
}
impl Playback {
    pub fn toggle_mute(&self) {
        let mut s = self.state.lock().unwrap();
        s.muted = !s.muted;
        s.epoch += 1;
        s.queue.clear();
        drop(s);
        if let Some(e) = self.changed.lock().unwrap().as_ref() {
            e.signal();
        }
    }
    pub fn muted(&self) -> bool {
        self.state.lock().unwrap().muted
    }
    pub fn label(&self) -> String {
        let s = self.state.lock().unwrap();
        if s.muted {
            "Audio: muted".into()
        } else if s.message.is_empty() {
            "Audio: connecting".into()
        } else {
            format!("Audio: {}", s.message)
        }
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        serde_json::json!({"status":s.message,"muted":s.muted,"source":s.source,"received_frames":s.received,"rendered_frames":s.rendered,"queued_frames":s.queue.frames,"dropped_frames":s.queue.dropped,"discontinuities":s.discontinuities,"rate":audio_wire::RATE,"codec":"PCM16 stereo"})
    }
    pub fn validate_source(&self, source: (u32, u64)) -> Result<()> {
        ensure!(
            self.state
                .lock()
                .unwrap()
                .source
                .is_none_or(|s| s == source),
            "Audio source differs from visual source"
        );
        Ok(())
    }
    fn status(&self, message: String, terminal: bool, notify: &dyn Fn()) {
        let mut state = self.state.lock().unwrap();
        if state.terminal {
            return;
        }
        state.message = message;
        state.terminal = terminal;
        drop(state);
        notify();
    }
}

pub fn client(
    mut stream: HyperVStream,
    playback: Arc<Playback>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<Session> {
    stream.set_read_timeout(None)?;
    let stop = Arc::new(Event::manual()?);
    let changed = Arc::new(Event::new()?);
    *playback.changed.lock().unwrap() = Some(changed.clone());
    let mut session = Session {
        control: stream.control_handle(),
        stop: stop.clone(),
        outbox: None,
        changed: Some(changed.clone()),
        threads: vec![],
    };
    let p = playback.clone();
    let done = stop.clone();
    let wake = changed.clone();
    let n = notify.clone();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let ready = match audio_wire::read(&mut stream)? {
                Message::Ready(ready) => ready,
                Message::End(error) => anyhow::bail!("{error}"),
                _ => anyhow::bail!("Audio source did not announce its format"),
            };
            p.state.lock().unwrap().source = Some((ready.pid, ready.hwnd));
            n();
            let mut next = None;
            loop {
                match audio_wire::read(&mut stream)? {
                    Message::Pcm(packet) => {
                        let count = packet.frames() as u64;
                        ensure!(
                            next.is_none_or(|n| packet.first_frame >= n),
                            "Reordered audio samples"
                        );
                        let mut s = p.state.lock().unwrap();
                        if next.is_some_and(|n| packet.first_frame != n)
                            || packet.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0
                        {
                            s.discontinuities += 1;
                            s.epoch += 1;
                            s.queue.clear();
                        }
                        next = Some(
                            packet
                                .first_frame
                                .checked_add(count)
                                .context("Audio sample index overflow")?,
                        );
                        s.received += count;
                        if !s.muted {
                            s.queue.push(packet);
                        }
                        drop(s);
                        wake.signal();
                    }
                    Message::End(error) => anyhow::bail!("{error}"),
                    Message::Ready(_) => anyhow::bail!("Repeated audio format"),
                }
            }
        })();
        if unsafe { WaitForSingleObject(done.handle(), 0) } != WAIT_OBJECT_0 {
            p.status(format!("stopped ({:#})", result.unwrap_err()), true, &*n);
        }
        done.signal();
        wake.signal();
    }));
    let control = session.control.control_handle();
    session.threads.push(thread::spawn(move || {
        let result = render(&playback, &stop, &changed, &*notify);
        if let Err(error) = result {
            playback.status(format!("output unavailable ({error:#})"), true, &*notify);
            stop.signal();
            let _ = control.shutdown();
        }
        playback.state.lock().unwrap().queue.clear();
    }));
    Ok(session)
}

fn render(playback: &Playback, stop: &Event, changed: &Event, notify: &dyn Fn()) -> Result<()> {
    let _com = Com::new()?;
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let endpoint = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("default output device")?;
        let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            0,
            0,
            &audio_capture::format(),
            None,
        )?;
        let ready = Event::new()?;
        client.SetEventHandle(ready.handle())?;
        let sink: IAudioRenderClient = client.GetService()?;
        let capacity = client.GetBufferSize()?;
        let mut epoch = 0;
        let mut started = false;
        playback.status("ready (PCM)".into(), false, notify);
        let result = (|| -> Result<()> {
            loop {
                if WaitForSingleObject(stop.handle(), 0) == WAIT_OBJECT_0 {
                    break;
                }
                let mut s = playback.state.lock().unwrap();
                if s.epoch != epoch {
                    if started {
                        client.Stop()?;
                    }
                    client.Reset()?;
                    started = false;
                    epoch = s.epoch;
                }
                let free = capacity
                    .checked_sub(client.GetCurrentPadding()?)
                    .context("Invalid audio padding")?;
                let frames = free.min(s.queue.frames as u32);
                if !s.muted && frames > 0 {
                    let data = sink.GetBuffer(frames)?;
                    let dst = std::slice::from_raw_parts_mut(data, frames as usize * 4);
                    let copied = s.queue.copy_into(dst);
                    debug_assert_eq!(copied, frames as usize);
                    sink.ReleaseBuffer(frames, 0)?;
                    s.rendered += u64::from(frames);
                    if !started {
                        client.Start()?;
                        started = true;
                    }
                }
                drop(s);
                let wait = WaitForMultipleObjects(
                    &[stop.handle(), changed.handle(), ready.handle()],
                    false,
                    INFINITE,
                );
                ensure!(wait.0 <= WAIT_OBJECT_0.0 + 2, "Audio render wait failed");
            }
            Ok(())
        })();
        let _ = client.Stop();
        let _ = client.Reset();
        result
    }
}
