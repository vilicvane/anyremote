//! Audio coding, transport and WASAPI rendering run independently from video.
#![allow(dead_code)]
use crate::{
    audio_capture::{self, Capture, Event},
    audio_codec::{Decoder, Encoder},
    audio_wire::{self, Config, Message, Packet, Profile, Queue},
};
use anyhow::{Context, Result, ensure};
use anyremote_probe::demo_transport::Stream as DemoStream;
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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
    ready: Option<(u32, u64)>,
    started: bool,
    config: Config,
    configure: bool,
    queue: Queue,
    end: Option<String>,
}
enum Work {
    Start(u32, u64, Config),
    Configure(Config),
    Samples(Packet),
    End(String),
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
    fn configure(&self, config: Config) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        ensure!(
            config.revision > s.config.revision,
            "Replayed audio configuration"
        );
        s.config = config;
        s.configure = true;
        s.queue.clear();
        self.changed.notify_one();
        Ok(())
    }
    fn take(&self) -> Work {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some(end) = s.end.take() {
                s.queue.clear();
                return Work::End(end);
            }
            if let Some((pid, hwnd)) = s.ready.take() {
                s.started = true;
                s.configure = false;
                return Work::Start(pid, hwnd, s.config);
            }
            if s.started && s.configure {
                s.configure = false;
                return Work::Configure(s.config);
            }
            if let Some(p) = s.queue.pop() {
                return Work::Samples(p);
            }
            s = self.changed.wait(s).unwrap();
        }
    }
}
pub struct Session {
    control: DemoStream,
    stop: Arc<Event>,
    outbox: Option<Arc<Outbox>>,
    changed: Option<Arc<Event>>,
    threads: Vec<JoinHandle<()>>,
    playback: Option<Arc<Playback>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(p) = &self.playback {
            p.state.lock().unwrap().control_closed = true;
            p.commands.notify_all();
        }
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
        if let Some(p) = &self.playback {
            let mut s = p.state.lock().unwrap();
            s.queue.clear();
            s.device_padding = 0;
            if !s.terminal {
                s.message = "closed".into();
                s.terminal = true;
            }
        }
    }
}
pub fn host(mut stream: DemoStream, pid: u32, hwnd: u64) -> Result<Session> {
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
        playback: None,
    };
    let q = outbox.clone();
    let done = stop.clone();
    let (mut peer, mut stream) = stream.split();
    let peer_stop = stop.clone();
    let commands = outbox.clone();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            loop {
                let Message::Configure(config) = audio_wire::read(&mut peer)? else {
                    anyhow::bail!("Unexpected client audio message");
                };
                commands.configure(config)?;
            }
        })();
        commands.finish(format!("Audio control closed: {:#}", result.unwrap_err()));
        peer_stop.signal();
    }));
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut source = None;
            let mut config = Config::default();
            let mut generation = 0u64;
            let mut encoder: Option<Encoder> = None;
            let mut next = None;
            loop {
                let work = q.take();
                let mut samples = None;
                let reset = match work {
                    Work::End(error) => {
                        audio_wire::write(&mut stream, &Message::End(error))?;
                        break;
                    }
                    Work::Start(pid, hwnd, new) => {
                        source = Some((pid, hwnd));
                        config = new;
                        true
                    }
                    Work::Configure(new) => {
                        config = new;
                        true
                    }
                    Work::Samples(packet) => {
                        let reset =
                            next.is_some_and(|n| packet.first_frame != n) || packet.flags & 1 != 0;
                        next = Some(packet.first_frame + packet.frames() as u64);
                        samples = Some(packet);
                        reset
                    }
                };
                if reset {
                    let new = Encoder::new(config.profile)?;
                    generation = generation
                        .checked_add(1)
                        .context("Audio generation exhausted")?;
                    let (pid, hwnd) = source.context("Audio samples before source announcement")?;
                    audio_wire::write(
                        &mut stream,
                        &Message::Ready(audio_wire::Ready {
                            pid,
                            hwnd,
                            rate: audio_wire::RATE,
                            channels: 2,
                            bits: 16,
                            generation,
                            config,
                            lookahead_frames: new.lookahead,
                        }),
                    )?;
                    encoder = Some(new);
                    if samples.is_none() {
                        next = None;
                    }
                }
                if let Some(packet) = samples {
                    for encoded in encoder
                        .as_mut()
                        .context("Audio encoder missing")?
                        .push(packet, generation)?
                    {
                        audio_wire::write(&mut stream, &Message::Data(encoded))?;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = audio_wire::write(
                &mut stream,
                &Message::End(format!("Audio encoding stopped: {error:#}")),
            );
        }
        done.signal();
        let _ = stream.shutdown();
    }));
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let _com = Com::new()?;
            let capture = Capture::start(pid)?;
            outbox.state.lock().unwrap().ready = Some((pid, hwnd));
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
    endpoint_info: Option<audio_capture::EndpointInfo>,
    queue: Queue,
    muted: bool,
    epoch: u64,
    received: u64,
    rendered: u64,
    discontinuities: u64,
    source: Option<(u32, u64)>,
    message: String,
    terminal: bool,
    requested: Config,
    active: Option<Config>,
    generation: u64,
    lookahead: u32,
    payload_bytes: u64,
    wire_bytes: u64,
    generation_frames: u64,
    device_padding: u32,
    control_closed: bool,
    rate_started: Option<Instant>,
}
impl PlaybackState {
    fn wire_kbps(&self) -> f64 {
        self.rate_started.map_or(0.0, |at| {
            self.wire_bytes as f64 * 8.0 / at.elapsed().as_secs_f64().max(0.001) / 1000.0
        })
    }
}
#[derive(Default)]
pub struct Playback {
    state: Mutex<PlaybackState>,
    changed: Mutex<Option<Arc<Event>>>,
    commands: Condvar,
}
impl Playback {
    pub fn endpoint_info(&self) -> Option<audio_capture::EndpointInfo> {
        self.state.lock().unwrap().endpoint_info.clone()
    }
    /// Microphone ingress shares the bounded renderer, but never falls back to
    /// the default speaker. Resets discard both software and WASAPI buffers.
    pub fn reset_ingress(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        s.muted = !enabled;
        s.epoch += 1;
        s.queue.clear();
    }
    pub fn push_ingress(&self, packet: Packet) {
        let mut s = self.state.lock().unwrap();
        if !s.muted {
            s.queue.push(packet);
        }
    }
    pub fn cycle_profile(&self) {
        let mut s = self.state.lock().unwrap();
        if s.terminal || s.control_closed {
            return;
        }
        let Some(revision) = s.requested.revision.checked_add(1) else {
            return;
        };
        s.requested = Config {
            revision,
            profile: s.requested.profile.next(),
        };
        s.queue.clear();
        s.epoch += 1;
        drop(s);
        self.commands.notify_one();
        if let Some(e) = self.changed.lock().unwrap().as_ref() {
            e.signal();
        }
    }
    pub fn profile_label(&self) -> &'static str {
        self.state.lock().unwrap().requested.profile.label()
    }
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
        } else if let Some(active) = s.active
            && !s.terminal
        {
            let profile = active.profile.label();
            let rate = s.wire_kbps();
            let buffered = (s.queue.frames as f64 + f64::from(s.device_padding)) / 48.0;
            if s.active != Some(s.requested) {
                format!("Switching to {}...", s.requested.profile.label())
            } else {
                format!("{profile}  |  {rate:.0} kbps  |  buffer {buffered:.0} ms")
            }
        } else {
            format!("Audio: {}", s.message)
        }
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let s = self.state.lock().unwrap();
        serde_json::json!({"status":s.message,"muted":s.muted,"source":s.source,"received_frames":s.received,"rendered_frames":s.rendered,"queued_frames":s.queue.frames,"dropped_frames":s.queue.dropped,"discontinuities":s.discontinuities,"rate":audio_wire::RATE,"codec":s.active.map(|a|a.profile),"requested":s.requested,"active":s.active,"generation":s.generation,"lookahead_frames":s.lookahead,"lookahead_ms":s.lookahead as f64/48.0,"packet_ms":s.active.map(|a|a.profile.frames() as f64/48.0),"target_payload_kbps":s.active.map(|a|if a.profile==Profile::Pcm {1536}else{128}),"payload_bytes":s.payload_bytes,"wire_bytes":s.wire_bytes,"generation_frames":s.generation_frames,"payload_kbps":if s.generation_frames>0{s.payload_bytes as f64*8.0*48.0/s.generation_frames as f64}else{0.0},"wire_kbps":s.wire_kbps(),"packetized_kbps":if s.generation_frames>0{s.wire_bytes as f64*8.0*48.0/s.generation_frames as f64}else{0.0},"software_queue_ms":s.queue.frames as f64/48.0,"device_padding_ms":s.device_padding as f64/48.0,"opus_version":opus::version()})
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
    mut stream: DemoStream,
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
        playback: Some(playback.clone()),
    };
    let (mut stream, mut commands) = stream.split();
    let command_playback = playback.clone();
    let command_stop = stop.clone();
    let command_control = session.control.control_handle();
    session.threads.push(thread::spawn(move || {
        let mut sent = 0;
        loop {
            let mut state = command_playback.state.lock().unwrap();
            while !state.control_closed && state.requested.revision == sent {
                state = command_playback.commands.wait(state).unwrap();
            }
            if state.control_closed {
                break;
            }
            let config = state.requested;
            drop(state);
            if audio_wire::write(&mut commands, &Message::Configure(config)).is_err() {
                command_stop.signal();
                let _ = command_control.shutdown();
                break;
            }
            sent = config.revision;
        }
    }));
    let p = playback.clone();
    let done = stop.clone();
    let wake = changed.clone();
    let n = notify.clone();
    session.threads.push(thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut current: Option<audio_wire::Ready> = None;
            let mut decoder: Option<Decoder> = None;
            let mut next = None;
            let mut last_notified = 0;
            loop {
                match audio_wire::read(&mut stream)? {
                    Message::Ready(ready) => {
                        ensure!(
                            current
                                .as_ref()
                                .is_none_or(|old| ready.generation > old.generation
                                    && ready.config.revision >= old.config.revision),
                            "Replayed audio generation"
                        );
                        let mut s = p.state.lock().unwrap();
                        ensure!(
                            s.source
                                .is_none_or(|source| source == (ready.pid, ready.hwnd)),
                            "Audio source identity changed"
                        );
                        ensure!(
                            ready.config.revision <= s.requested.revision,
                            "Unrequested audio configuration"
                        );
                        ensure!(
                            ready.config.revision != s.requested.revision
                                || ready.config == s.requested,
                            "Audio configuration differs from request"
                        );
                        if current.is_some() && current.as_ref().unwrap().config == ready.config {
                            s.discontinuities += 1;
                        }
                        s.source = Some((ready.pid, ready.hwnd));
                        s.active = Some(ready.config);
                        s.generation = ready.generation;
                        s.lookahead = ready.lookahead_frames;
                        s.queue.clear();
                        s.epoch += 1;
                        s.payload_bytes = 0;
                        s.wire_bytes = 0;
                        s.generation_frames = 0;
                        s.rate_started = Some(Instant::now());
                        drop(s);
                        decoder = Some(Decoder::new(ready.config.profile)?);
                        current = Some(ready);
                        next = None;
                        wake.signal();
                        n();
                    }
                    Message::Data(encoded) => {
                        let ready = current.as_ref().context("Audio data before format")?;
                        ensure!(
                            encoded.generation == ready.generation,
                            "Audio data from a stale generation"
                        );
                        let count = u64::from(encoded.frames);
                        ensure!(
                            next.is_none_or(|n| encoded.first_frame == n),
                            "Audio sample gap without a new codec generation"
                        );
                        next = Some(
                            encoded
                                .first_frame
                                .checked_add(count)
                                .context("Audio sample index overflow")?,
                        );
                        let payload_bytes = encoded.data.len() as u64;
                        let wire_bytes = encoded.wire_bytes() as u64;
                        let packet = decoder
                            .as_mut()
                            .context("Missing audio decoder")?
                            .decode(encoded)?;
                        let mut s = p.state.lock().unwrap();
                        s.received += count;
                        s.payload_bytes += payload_bytes;
                        s.wire_bytes += wire_bytes;
                        s.generation_frames += count;
                        if !s.muted && ready.config == s.requested {
                            s.queue.push(packet);
                        }
                        // Statistics follow sample arrival, once per audio second.
                        // This is never used to delay capture, coding or rendering.
                        let update = s.received - last_notified >= u64::from(audio_wire::RATE);
                        if update {
                            last_notified = s.received;
                        }
                        drop(s);
                        wake.signal();
                        if update {
                            n();
                        }
                    }
                    Message::End(error) => anyhow::bail!("{error}"),
                    Message::Configure(_) => anyhow::bail!("Unexpected server audio command"),
                }
            }
        })();
        if unsafe { WaitForSingleObject(done.handle(), 0) } != WAIT_OBJECT_0 {
            p.status(format!("stopped ({:#})", result.unwrap_err()), true, &*n);
        }
        done.signal();
        wake.signal();
        p.state.lock().unwrap().control_closed = true;
        p.commands.notify_all();
    }));
    let control = session.control.control_handle();
    session.threads.push(thread::spawn(move || {
        let result = render(&playback, &stop, &changed, &*notify, None);
        if let Err(error) = result {
            playback.status(format!("output unavailable ({error:#})"), true, &*notify);
            stop.signal();
            let _ = control.shutdown();
        }
        playback.state.lock().unwrap().queue.clear();
    }));
    Ok(session)
}

pub fn render(
    playback: &Playback,
    stop: &Event,
    changed: &Event,
    notify: &dyn Fn(),
    endpoint_id: Option<&str>,
) -> Result<()> {
    let _com = Com::new()?;
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let endpoint = if let Some(id) = endpoint_id {
            let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
            enumerator
                .GetDevice(windows::core::PCWSTR(wide.as_ptr()))
                .context("configured virtual microphone ingress")?
        } else {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("default output device")?
        };
        let direction: IMMEndpoint = windows::core::Interface::cast(&endpoint)?;
        ensure!(
            direction.GetDataFlow()? == eRender,
            "Configured ingress is not a render endpoint"
        );
        // An explicit endpoint is the virtual microphone ingress. Keep its
        // PCM free of optional render effects; normal speakers keep user effects.
        let processing = if endpoint_id.is_some() {
            audio_capture::Processing::Raw
        } else {
            audio_capture::Processing::System
        };
        let (client, info) = audio_capture::open_endpoint(&endpoint, processing)?;
        playback.state.lock().unwrap().endpoint_info = Some(info);
        let ready = Event::new()?;
        client.SetEventHandle(ready.handle())?;
        let sink: IAudioRenderClient = client.GetService()?;
        let capacity = client.GetBufferSize()?;
        let mut epoch = 0;
        let mut started = false;
        playback.status("ready".into(), false, notify);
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
                s.device_padding = client.GetCurrentPadding()?;
                let free = capacity
                    .checked_sub(s.device_padding)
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

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(first: u64) -> Packet {
        Packet {
            first_frame: first,
            qpc_100ns: 0,
            flags: 0,
            pcm: vec![0; 480 * 4],
        }
    }
    #[test]
    fn configuration_coalesces_and_discards_old_queued_samples() {
        let q = Outbox::default();
        q.state.lock().unwrap().ready = Some((42, 43));
        q.configure(Config {
            revision: 1,
            profile: Profile::Pcm,
        })
        .unwrap();
        q.configure(Config {
            revision: 2,
            profile: Profile::Opus10,
        })
        .unwrap();
        assert!(matches!(
            q.take(),
            Work::Start(
                42,
                43,
                Config {
                    revision: 2,
                    profile: Profile::Opus10
                }
            )
        ));
        q.state.lock().unwrap().queue.push(packet(0));
        q.configure(Config {
            revision: 3,
            profile: Profile::Pcm,
        })
        .unwrap();
        assert!(matches!(
            q.take(),
            Work::Configure(Config {
                revision: 3,
                profile: Profile::Pcm
            })
        ));
        assert_eq!(q.state.lock().unwrap().queue.frames, 0);
        assert!(
            q.configure(Config {
                revision: 3,
                profile: Profile::Opus5
            })
            .is_err()
        );
        q.finish("closed".into());
        assert!(matches!(q.take(), Work::End(_)));
    }
    #[test]
    fn mute_and_codec_change_revoke_buffered_samples_without_replaying() {
        let p = Playback::default();
        p.state.lock().unwrap().queue.push(packet(0));
        p.toggle_mute();
        assert!(p.muted());
        assert_eq!(p.state.lock().unwrap().queue.frames, 0);
        p.cycle_profile();
        let s = p.state.lock().unwrap();
        assert!(s.muted);
        assert_eq!(
            s.requested,
            Config {
                revision: 1,
                profile: Profile::Opus10
            }
        );
        assert_eq!(s.epoch, 2);
        drop(s);
        p.toggle_mute();
        assert!(!p.muted());
        assert_eq!(p.state.lock().unwrap().queue.frames, 0);
    }
}
