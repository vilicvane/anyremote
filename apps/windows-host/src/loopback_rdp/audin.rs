//! Native `[MS-RDPEAI]` (`AUDIO_INPUT` DVC) virtual microphone responder and
//! real-time PCM injector for Windows Session 0 headless loopback RDP.
//!
//! When Windows opens the `AUDIO_INPUT` dynamic virtual channel inside the
//! exclusive RDP session, `rdpendp.dll` automatically exposes a native
//! `"Remote Audio"` capture endpoint to every app in the session without any
//! third-party driver. Windows sends `MSG_SNDIN_OPEN` only while an app is
//! actually recording and `MSG_SNDIN_CLOSE` when recording stops, enabling
//! demand-driven passthrough on the client.

use crate::loopback_rdp::protocol::{push_u32_le, read_u16_le, read_u32_le};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, SetEvent,
            SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
        },
    },
    core::PCWSTR,
};

pub(crate) const AUDIO_INPUT_CHANNEL_NAME: &str = "AUDIO_INPUT";

pub(crate) const PIPE_MSG_DEMAND_OPEN: u8 = 0x01;
pub(crate) const PIPE_MSG_DEMAND_CLOSE: u8 = 0x02;
pub(crate) const PIPE_MSG_PCM: u8 = 0x10;
pub(crate) const PIPE_MSG_RESET: u8 = 0x11;

const MSG_SNDIN_VERSION: u8 = 0x01;
const MSG_SNDIN_FORMATS: u8 = 0x02;
const MSG_SNDIN_OPEN: u8 = 0x03;
const MSG_SNDIN_OPEN_REPLY: u8 = 0x04;
const MSG_SNDIN_DATA_INCOMING: u8 = 0x05;
const MSG_SNDIN_DATA: u8 = 0x06;
const MSG_SNDIN_FORMATCHANGE: u8 = 0x07;

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM` (`{00000001-0000-0010-8000-00AA00389B71}`).
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

const AUDIN_MAX_CONTROL_PDU_BYTES: usize = 64 * 1024;
const MAX_RING_DURATION_MS: usize = 120;
const FADE_OUT_MS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AudioInputFormat {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) bits_per_sample: u16,
    pub(crate) block_align: u16,
    pub(crate) frames_per_packet: u32,
}

impl AudioInputFormat {
    pub(crate) fn packet_bytes(self) -> usize {
        (self.frames_per_packet as usize)
            .saturating_mul(self.block_align as usize)
            .max(self.block_align as usize)
    }

    pub(crate) fn packet_duration(self) -> Duration {
        let rate = u64::from(self.sample_rate.max(8_000));
        let frames = u64::from(self.frames_per_packet.max(1));
        let nanos = frames.saturating_mul(1_000_000_000) / rate;
        Duration::from_nanos(nanos.clamp(2_000_000, 500_000_000))
    }

    pub(crate) fn encode_pipe_open(self) -> [u8; 11] {
        let mut out = [0u8; 11];
        out[0] = PIPE_MSG_DEMAND_OPEN;
        out[1..5].copy_from_slice(&self.sample_rate.to_le_bytes());
        out[5..7].copy_from_slice(&self.channels.to_le_bytes());
        out[7..11].copy_from_slice(&self.frames_per_packet.to_le_bytes());
        out
    }

    pub(crate) fn decode_pipe_open(buf: &[u8]) -> Option<Self> {
        if buf.len() < 11 || buf[0] != PIPE_MSG_DEMAND_OPEN {
            return None;
        }
        let sample_rate = u32::from_le_bytes(buf[1..5].try_into().ok()?);
        let channels = u16::from_le_bytes(buf[5..7].try_into().ok()?);
        let frames_per_packet = u32::from_le_bytes(buf[7..11].try_into().ok()?);
        if sample_rate == 0 || !(1..=2).contains(&channels) || frames_per_packet == 0 {
            return None;
        }
        Some(Self {
            sample_rate,
            channels,
            bits_per_sample: 16,
            block_align: channels * 2,
            frames_per_packet,
        })
    }
}

#[derive(Clone, Debug)]
struct WireAudioFormat {
    raw: Vec<u8>,
    tag: u16,
    channels: u16,
    sample_rate: u32,
    block_align: u16,
    bits_per_sample: u16,
    is_pcm16: bool,
}

fn parse_wire_audio_format(buf: &[u8], off: usize) -> Option<(WireAudioFormat, usize)> {
    if off + 18 > buf.len() {
        return None;
    }
    let tag = read_u16_le(buf, off);
    let channels = read_u16_le(buf, off + 2);
    let sample_rate = read_u32_le(buf, off + 4);
    let block_align = read_u16_le(buf, off + 12);
    let bits_per_sample = read_u16_le(buf, off + 14);
    let cb_size = read_u16_le(buf, off + 16) as usize;
    let total = 18usize.checked_add(cb_size)?;
    if off + total > buf.len() {
        return None;
    }
    let data = &buf[off + 18..off + total];
    let is_pcm_tag = tag == WAVE_FORMAT_PCM
        || (tag == WAVE_FORMAT_EXTENSIBLE
            && data.len() >= 22
            && data[6..22] == KSDATAFORMAT_SUBTYPE_PCM);
    let expected_align = channels.saturating_mul(2);
    let is_pcm16 = is_pcm_tag
        && bits_per_sample == 16
        && (1..=2).contains(&channels)
        && (8_000..=96_000).contains(&sample_rate)
        && block_align == expected_align;
    Some((
        WireAudioFormat {
            raw: buf[off..off + total].to_vec(),
            tag,
            channels,
            sample_rate,
            block_align,
            bits_per_sample,
            is_pcm16,
        },
        off + total,
    ))
}

fn format_preference_score(fmt: &WireAudioFormat) -> Option<u32> {
    if !fmt.is_pcm16 {
        return None;
    }
    let mut score = 100u32;
    if fmt.tag == WAVE_FORMAT_PCM {
        score += 50;
    }
    match fmt.sample_rate {
        48_000 => score += 1_000,
        44_100 => score += 700,
        32_000 => score += 500,
        24_000 => score += 400,
        16_000 => score += 300,
        _ => score += 100,
    }
    if fmt.channels == 2 {
        score += 200;
    } else if fmt.channels == 1 {
        score += 100;
    }
    Some(score)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AudinEvent {
    Opened(AudioInputFormat),
    Closed,
}

#[derive(Default)]
pub(crate) struct AudinProtocol {
    pending: Vec<u8>,
    expected_len: Option<usize>,
    negotiated_formats: Vec<WireAudioFormat>,
    active_format: Option<AudioInputFormat>,
}

impl AudinProtocol {
    pub(crate) fn handle_dvc_chunk(
        &mut self,
        is_first: bool,
        first_total_len: Option<usize>,
        data: &[u8],
    ) -> (Vec<Vec<u8>>, Vec<AudinEvent>) {
        if is_first {
            self.pending.clear();
            self.expected_len = first_total_len;
            if first_total_len.is_some_and(|len| len > AUDIN_MAX_CONTROL_PDU_BYTES) {
                self.expected_len = None;
                return (Vec::new(), Vec::new());
            }
            self.pending.extend_from_slice(data);
        } else if self.expected_len.is_some() {
            if self.pending.len().saturating_add(data.len()) > AUDIN_MAX_CONTROL_PDU_BYTES {
                self.pending.clear();
                self.expected_len = None;
                return (Vec::new(), Vec::new());
            }
            self.pending.extend_from_slice(data);
        } else {
            return self.handle_pdu(data);
        }

        if let Some(expected) = self.expected_len
            && self.pending.len() >= expected
        {
            let mut msg = std::mem::take(&mut self.pending);
            msg.truncate(expected);
            self.expected_len = None;
            return self.handle_pdu(&msg);
        }
        (Vec::new(), Vec::new())
    }

    pub(crate) fn handle_pdu(&mut self, pdu: &[u8]) -> (Vec<Vec<u8>>, Vec<AudinEvent>) {
        let mut replies = Vec::new();
        let mut events = Vec::new();
        let Some(&msg_id) = pdu.first() else {
            return (replies, events);
        };
        match msg_id {
            MSG_SNDIN_VERSION if pdu.len() >= 5 => {
                let server_ver = read_u32_le(pdu, 1);
                let client_ver = server_ver.clamp(1, 2);
                let mut reply = Vec::with_capacity(5);
                reply.push(MSG_SNDIN_VERSION);
                push_u32_le(&mut reply, client_ver);
                replies.push(reply);
            }
            MSG_SNDIN_FORMATS if pdu.len() >= 9 => {
                let num_formats = read_u32_le(pdu, 1) as usize;
                let mut off = 9usize;
                let mut parsed = Vec::new();
                for _ in 0..num_formats.min(128) {
                    let Some((fmt, next_off)) = parse_wire_audio_format(pdu, off) else {
                        break;
                    };
                    parsed.push(fmt);
                    off = next_off;
                }
                let best = parsed
                    .into_iter()
                    .filter_map(|f| format_preference_score(&f).map(|s| (s, f)))
                    .max_by_key(|(s, _)| *s)
                    .map(|(_, f)| f);

                self.negotiated_formats.clear();
                let mut reply = Vec::new();
                reply.push(MSG_SNDIN_FORMATS);
                if let Some(chosen) = best {
                    let total_size = 9u32 + chosen.raw.len() as u32;
                    push_u32_le(&mut reply, 1);
                    push_u32_le(&mut reply, total_size);
                    reply.extend_from_slice(&chosen.raw);
                    self.negotiated_formats.push(chosen);
                } else {
                    push_u32_le(&mut reply, 0);
                    push_u32_le(&mut reply, 9);
                }
                replies.push(reply);
            }
            MSG_SNDIN_OPEN if pdu.len() >= 9 => {
                let frames_per_packet = read_u32_le(pdu, 1);
                let initial_format = read_u32_le(pdu, 5);
                // Per [MS-RDPEAI] 2.2.2.3, `initialFormat` indexes the agreed wire
                // format from our `MSG_SNDIN_FORMATS` reply, whereas the trailing
                // `captureFormat` (offset 9) is only the server app's local capture
                // hint (often 32-bit float `WAVE_FORMAT_EXTENSIBLE`). Always prefer
                // our negotiated PCM wire format first.
                let (reply_format_idx, open_fmt) =
                    if let Some(fmt) = self.negotiated_formats.get(initial_format as usize) {
                        (initial_format, Some(fmt.clone()))
                    } else if let Some(fmt) = self.negotiated_formats.first() {
                        (0, Some(fmt.clone()))
                    } else {
                        (
                            initial_format,
                            parse_wire_audio_format(pdu, 9)
                                .map(|(f, _)| f)
                                .filter(|f| f.is_pcm16),
                        )
                    };

                if let Some(fmt) = open_fmt.filter(|f| f.is_pcm16) {
                    let frames = if frames_per_packet == 0 {
                        (fmt.sample_rate / 100).max(1)
                    } else {
                        frames_per_packet
                    };
                    let active = AudioInputFormat {
                        sample_rate: fmt.sample_rate,
                        channels: fmt.channels,
                        bits_per_sample: fmt.bits_per_sample,
                        block_align: fmt.block_align,
                        frames_per_packet: frames,
                    };
                    self.active_format = Some(active);

                    let mut fmt_change = Vec::with_capacity(5);
                    fmt_change.push(MSG_SNDIN_FORMATCHANGE);
                    push_u32_le(&mut fmt_change, reply_format_idx);
                    replies.push(fmt_change);

                    let mut open_reply = Vec::with_capacity(5);
                    open_reply.push(MSG_SNDIN_OPEN_REPLY);
                    push_u32_le(&mut open_reply, 0); // S_OK
                    replies.push(open_reply);

                    events.push(AudinEvent::Opened(active));
                } else {
                    let mut open_reply = Vec::with_capacity(5);
                    open_reply.push(MSG_SNDIN_OPEN_REPLY);
                    push_u32_le(&mut open_reply, 0x8007_0057); // E_INVALIDARG
                    replies.push(open_reply);
                }
            }
            MSG_SNDIN_FORMATCHANGE if pdu.len() >= 5 => {
                let new_idx = read_u32_le(pdu, 1);
                if let Some(fmt) = self.negotiated_formats.get(new_idx as usize)
                    && let Some(active) = &mut self.active_format
                {
                    active.sample_rate = fmt.sample_rate;
                    active.channels = fmt.channels;
                    active.bits_per_sample = fmt.bits_per_sample;
                    active.block_align = fmt.block_align;
                    events.push(AudinEvent::Opened(*active));
                }
                let mut reply = Vec::with_capacity(5);
                reply.push(MSG_SNDIN_FORMATCHANGE);
                push_u32_le(&mut reply, new_idx);
                replies.push(reply);
            }
            _ => {}
        }
        (replies, events)
    }

    pub(crate) fn close_channel(&mut self) -> Option<AudinEvent> {
        self.pending.clear();
        self.expected_len = None;
        self.active_format.take().map(|_| AudinEvent::Closed)
    }
}

struct OwnedEvent(HANDLE);
// SAFETY: Win32 kernel event handles are synchronized across threads by the OS.
unsafe impl Send for OwnedEvent {}
// SAFETY: Win32 event handles have no thread affinity.
unsafe impl Sync for OwnedEvent {}
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: closes owned kernel handle once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct AudioRing {
    bytes: VecDeque<u8>,
    max_bytes: usize,
    block_align: usize,
    channels: u16,
    sample_rate: u32,
    was_active: bool,
    last_samples: [i16; 2],
}

impl AudioRing {
    fn configure(&mut self, fmt: AudioInputFormat) {
        let block_align = (fmt.block_align as usize).max(2);
        let max_frames = (fmt.sample_rate as usize).saturating_mul(MAX_RING_DURATION_MS) / 1_000;
        let max_bytes = max_frames
            .saturating_mul(block_align)
            .max(fmt.packet_bytes() * 2);
        self.bytes.clear();
        self.max_bytes = max_bytes;
        self.block_align = block_align;
        self.channels = fmt.channels.clamp(1, 2);
        self.sample_rate = fmt.sample_rate.max(8_000);
        self.was_active = false;
        self.last_samples = [0, 0];
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.was_active = false;
        self.last_samples = [0, 0];
    }

    fn push(&mut self, pcm: &[u8]) {
        if self.block_align == 0 || self.max_bytes == 0 {
            return;
        }
        let aligned_len = pcm.len() - (pcm.len() % self.block_align);
        if aligned_len == 0 {
            return;
        }
        let slice = &pcm[..aligned_len];
        if slice.len() >= self.max_bytes {
            self.bytes.clear();
            let keep = self.max_bytes - (self.max_bytes % self.block_align);
            let start = slice.len() - keep;
            self.bytes.extend(&slice[start..]);
            return;
        }
        self.bytes.extend(slice);
        if self.bytes.len() > self.max_bytes {
            let excess = self.bytes.len() - self.max_bytes;
            let drop_bytes = excess.div_ceil(self.block_align) * self.block_align;
            let drop_bytes = drop_bytes.min(self.bytes.len());
            self.bytes.drain(..drop_bytes);
        }
    }

    fn pull(&mut self, packet_bytes: usize) -> Vec<u8> {
        let mut out = vec![0u8; packet_bytes];
        let block_align = self.block_align.max(2);
        let avail_aligned = self.bytes.len() - (self.bytes.len() % block_align);
        let take = avail_aligned.min(packet_bytes);
        if take > 0 {
            for b in &mut out[..take] {
                *b = self.bytes.pop_front().unwrap_or(0);
            }
            let last_off = take - block_align;
            self.last_samples[0] = i16::from_le_bytes([out[last_off], out[last_off + 1]]);
            if self.channels == 2 && block_align >= 4 {
                self.last_samples[1] = i16::from_le_bytes([out[last_off + 2], out[last_off + 3]]);
            } else {
                self.last_samples[1] = self.last_samples[0];
            }
            self.was_active = true;
            if take < packet_bytes {
                self.write_fade_out(&mut out[take..]);
                self.was_active = false;
            }
        } else if self.was_active {
            self.write_fade_out(&mut out);
            self.was_active = false;
        }
        out
    }

    fn write_fade_out(&mut self, dst: &mut [u8]) {
        let block_align = self.block_align.max(2);
        let fade_frames = ((self.sample_rate as usize) * FADE_OUT_MS / 1_000).max(1);
        let dst_frames = dst.len() / block_align;
        let count = fade_frames.min(dst_frames);
        for i in 0..count {
            let gain = (count - 1 - i) as f32 / count as f32;
            let off = i * block_align;
            let s0 = (f32::from(self.last_samples[0]) * gain).round() as i16;
            dst[off..off + 2].copy_from_slice(&s0.to_le_bytes());
            if self.channels == 2 && block_align >= 4 {
                let s1 = (f32::from(self.last_samples[1]) * gain).round() as i16;
                dst[off + 2..off + 4].copy_from_slice(&s1.to_le_bytes());
            }
        }
        self.last_samples = [0, 0];
    }
}

/// Shared state bridged between the Session 0 RDP `AUDIO_INPUT` DVC handler and
/// `AudioInputPipeServer` talking to user-session `anyremote-windows-host`.
pub(crate) struct AudioInputShared {
    demand: Mutex<Option<AudioInputFormat>>,
    demand_event: OwnedEvent,
    ring: Mutex<AudioRing>,
}

impl AudioInputShared {
    pub(crate) fn new() -> anyhow::Result<Arc<Self>> {
        // SAFETY: creates an unnamed manual-reset event owned by AudioInputShared.
        let handle = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Arc::new(Self {
            demand: Mutex::new(None),
            demand_event: OwnedEvent(handle),
            ring: Mutex::new(AudioRing::default()),
        }))
    }

    pub(crate) fn demand_event_handle(&self) -> HANDLE {
        self.demand_event.0
    }

    pub(crate) fn current_demand(&self) -> Option<AudioInputFormat> {
        *self.demand.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn set_demand(&self, next: Option<AudioInputFormat>) {
        {
            let mut guard = self.demand.lock().unwrap_or_else(|e| e.into_inner());
            if *guard == next {
                return;
            }
            *guard = next;
        }
        {
            let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            match next {
                Some(fmt) => ring.configure(fmt),
                None => ring.clear(),
            }
        }
        // SAFETY: signals owned manual-reset event to notify pipe server.
        unsafe {
            let _ = SetEvent(self.demand_event.0);
        }
    }

    pub(crate) fn push_pcm(&self, pcm: &[u8]) {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pcm);
    }

    pub(crate) fn reset_pcm(&self) {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn pull_packet(&self, packet_bytes: usize) -> Vec<u8> {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pull(packet_bytes)
    }
}

/// Real-time paced `MSG_SNDIN_DATA_INCOMING` + `MSG_SNDIN_DATA` injector active
/// strictly while a remote app holds `AUDIO_INPUT` open.
pub(crate) struct AudinInjector {
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedEvent>,
    thread: Option<JoinHandle<()>>,
}

impl AudinInjector {
    pub(crate) fn start(
        channel_id: u32,
        format: AudioInputFormat,
        shared: Arc<AudioInputShared>,
        send_dvc: Arc<dyn Fn(u32, Vec<u8>) + Send + Sync>,
    ) -> anyhow::Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        // SAFETY: creates a private manual-reset stop event owned by AudinInjector.
        let stop_raw = unsafe { CreateEventW(None, true, false, None)? };
        let stop_event = Arc::new(OwnedEvent(stop_raw));

        let thread_stop_flag = Arc::clone(&stop_flag);
        let thread_stop_event = Arc::clone(&stop_event);
        let thread = thread::Builder::new()
            .name(format!("anyremote-rdp-audin-{channel_id}"))
            .spawn(move || {
                run_audin_injector(
                    channel_id,
                    format,
                    shared,
                    send_dvc,
                    thread_stop_flag,
                    thread_stop_event,
                );
            })?;

        Ok(Self {
            stop_flag,
            stop_event,
            thread: Some(thread),
        })
    }
}

impl Drop for AudinInjector {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        // SAFETY: signals owned stop event to wake injector thread promptly.
        unsafe {
            let _ = SetEvent(self.stop_event.0);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_audin_injector(
    channel_id: u32,
    format: AudioInputFormat,
    shared: Arc<AudioInputShared>,
    send_dvc: Arc<dyn Fn(u32, Vec<u8>) + Send + Sync>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedEvent>,
) {
    let packet_bytes = format.packet_bytes();
    let interval = format.packet_duration();

    // SAFETY: creates a high-resolution waitable timer owned by this thread.
    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    };
    let Ok(timer) = timer else {
        return;
    };
    let timer = OwnedEvent(timer);
    let mut next_tick = Instant::now();

    while !stop_flag.load(Ordering::Acquire) {
        let pcm = shared.pull_packet(packet_bytes);
        send_dvc(channel_id, vec![MSG_SNDIN_DATA_INCOMING]);
        let mut data_pdu = Vec::with_capacity(1 + pcm.len());
        data_pdu.push(MSG_SNDIN_DATA);
        data_pdu.extend_from_slice(&pcm);
        send_dvc(channel_id, data_pdu);

        next_tick += interval;
        let now = Instant::now();
        if next_tick + interval * 4 < now {
            // Rebase after a host sleep/resume or scheduling pause instead of bursting.
            next_tick = now + interval;
        }
        let wait_dur = next_tick.saturating_duration_since(now);
        if wait_dur.is_zero() {
            continue;
        }
        let due_100ns = -((wait_dur.as_nanos() / 100).max(1) as i64);
        // SAFETY: arms owned waitable timer with relative negative 100ns due time.
        if unsafe { SetWaitableTimer(timer.0, &due_100ns, 0, None, None, false) }.is_err() {
            break;
        }
        let handles = [stop_event.0, timer.0];
        let wait_ms = (wait_dur.as_millis() as u32).saturating_add(100).max(200);
        // SAFETY: waits on two owned kernel handles until stop or next audio cadence tick.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
    }
}

/// Converts 48 kHz stereo i16 LE PCM to the negotiated `AUDIO_INPUT` format
/// (matching channels and sample rate via linear resampling if non-48 kHz).
pub(crate) fn convert_stereo_48k_pcm(pcm: &[u8], target: AudioInputFormat) -> Vec<u8> {
    let in_frames = pcm.len() / 4;
    if in_frames == 0 {
        return Vec::new();
    }
    if target.sample_rate == 48_000 && target.channels == 2 {
        return pcm[..in_frames * 4].to_vec();
    }
    if target.sample_rate == 48_000 && target.channels == 1 {
        let mut out = Vec::with_capacity(in_frames * 2);
        for frame in pcm[..in_frames * 4].as_chunks::<4>().0 {
            let l = i32::from(i16::from_le_bytes([frame[0], frame[1]]));
            let r = i32::from(i16::from_le_bytes([frame[2], frame[3]]));
            let mono = ((l + r) / 2) as i16;
            out.extend_from_slice(&mono.to_le_bytes());
        }
        return out;
    }
    let ratio = 48_000.0f64 / f64::from(target.sample_rate.max(8_000));
    let out_frames = ((in_frames as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_frames * usize::from(target.channels) * 2);
    let sample_at = |idx: usize, ch: usize| -> f64 {
        let i = idx.min(in_frames - 1);
        let off = i * 4 + ch * 2;
        f64::from(i16::from_le_bytes([pcm[off], pcm[off + 1]]))
    };
    for i in 0..out_frames {
        let pos = (i as f64) * ratio;
        let idx = (pos.floor() as usize).min(in_frames - 1);
        let frac = pos - (idx as f64);
        let l = sample_at(idx, 0) * (1.0 - frac) + sample_at(idx + 1, 0) * frac;
        let r = sample_at(idx, 1) * (1.0 - frac) + sample_at(idx + 1, 1) * frac;
        if target.channels == 1 {
            let m = ((l + r) * 0.5).round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&m.to_le_bytes());
        } else {
            let sl = l.round().clamp(-32768.0, 32767.0) as i16;
            let sr = r.round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&sl.to_le_bytes());
            out.extend_from_slice(&sr.to_le_bytes());
        }
    }
    out
}

/// Helper to build a synthetic `AUDIO_FORMAT` wire entry for tests.
#[cfg(test)]
fn encode_pcm_format(sample_rate: u32, channels: u16) -> Vec<u8> {
    use crate::loopback_rdp::protocol::push_u16_le;
    let block_align = channels * 2;
    let avg_bytes = sample_rate * u32::from(block_align);
    let mut b = Vec::with_capacity(18);
    push_u16_le(&mut b, WAVE_FORMAT_PCM);
    push_u16_le(&mut b, channels);
    push_u32_le(&mut b, sample_rate);
    push_u32_le(&mut b, avg_bytes);
    push_u16_le(&mut b, block_align);
    push_u16_le(&mut b, 16);
    push_u16_le(&mut b, 0);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audin_handshake_selects_48k_stereo_pcm_and_emits_open_close_events() {
        let mut proto = AudinProtocol::default();

        // 1. Version negotiation (server v2 -> client v2)
        let mut ver = vec![MSG_SNDIN_VERSION];
        push_u32_le(&mut ver, 2);
        let (replies, events) = proto.handle_pdu(&ver);
        assert!(events.is_empty());
        assert_eq!(replies, vec![vec![MSG_SNDIN_VERSION, 2, 0, 0, 0]]);

        // 2. Formats negotiation: offer 16k mono, 44.1k stereo, 48k mono, 48k stereo
        let f1 = encode_pcm_format(16_000, 1);
        let f2 = encode_pcm_format(44_100, 2);
        let f3 = encode_pcm_format(48_000, 1);
        let f4 = encode_pcm_format(48_000, 2);
        let mut fmts = vec![MSG_SNDIN_FORMATS];
        push_u32_le(&mut fmts, 4);
        push_u32_le(
            &mut fmts,
            9 + (f1.len() + f2.len() + f3.len() + f4.len()) as u32,
        );
        fmts.extend_from_slice(&f1);
        fmts.extend_from_slice(&f2);
        fmts.extend_from_slice(&f3);
        fmts.extend_from_slice(&f4);

        // Deliver fragmented across two DVC chunks to test reassembly too.
        let split = fmts.len() / 2;
        let (r_a, e_a) = proto.handle_dvc_chunk(true, Some(fmts.len()), &fmts[..split]);
        assert!(r_a.is_empty() && e_a.is_empty());
        let (r_b, e_b) = proto.handle_dvc_chunk(false, None, &fmts[split..]);
        assert!(e_b.is_empty());
        assert_eq!(r_b.len(), 1);
        assert_eq!(r_b[0][0], MSG_SNDIN_FORMATS);
        assert_eq!(read_u32_le(&r_b[0], 1), 1);
        assert_eq!(&r_b[0][9..], f4.as_slice());

        // 3. Open (480 frames = 10ms @ 48kHz) with a realistic Windows 32-bit float
        // WAVE_FORMAT_EXTENSIBLE `captureFormat` hint; `initialFormat = 0` must still
        // select our negotiated 48 kHz stereo 16-bit PCM wire format and emit exact
        // [MS-RDPEAI] wire opcodes (`0x07` FORMATCHANGE before `0x04` OPEN_REPLY).
        let mut open = vec![0x03];
        push_u32_le(&mut open, 480);
        push_u32_le(&mut open, 0);
        let mut float_capture = Vec::new();
        crate::loopback_rdp::protocol::push_u16_le(&mut float_capture, WAVE_FORMAT_EXTENSIBLE);
        crate::loopback_rdp::protocol::push_u16_le(&mut float_capture, 1);
        push_u32_le(&mut float_capture, 48_000);
        push_u32_le(&mut float_capture, 48_000 * 4);
        crate::loopback_rdp::protocol::push_u16_le(&mut float_capture, 4);
        crate::loopback_rdp::protocol::push_u16_le(&mut float_capture, 32);
        crate::loopback_rdp::protocol::push_u16_le(&mut float_capture, 22);
        float_capture.extend_from_slice(&[0u8; 22]);
        open.extend_from_slice(&float_capture);
        let (replies, events) = proto.handle_pdu(&open);
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0], vec![0x07, 0, 0, 0, 0]);
        assert_eq!(replies[1], vec![0x04, 0, 0, 0, 0]);
        assert_eq!(
            events,
            vec![AudinEvent::Opened(AudioInputFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 16,
                block_align: 4,
                frames_per_packet: 480,
            })]
        );

        // 4. Close via DYNVC_CLOSE
        assert_eq!(proto.close_channel(), Some(AudinEvent::Closed));
        assert_eq!(proto.close_channel(), None);
    }

    #[test]
    fn injector_emits_spec_wire_data_incoming_and_data_pdus() {
        let fmt = AudioInputFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            block_align: 4,
            frames_per_packet: 480,
        };
        let shared = AudioInputShared::new().unwrap();
        shared.set_demand(Some(fmt));
        let mut tone = Vec::with_capacity(1920);
        for _ in 0..480 {
            tone.extend_from_slice(&12_345i16.to_le_bytes());
            tone.extend_from_slice(&(-12_345i16).to_le_bytes());
        }
        shared.push_pcm(&tone);

        let sent = Arc::new(Mutex::new(Vec::<(u32, Vec<u8>)>::new()));
        let tx_sent = Arc::clone(&sent);
        let injector = AudinInjector::start(
            42,
            fmt,
            Arc::clone(&shared),
            Arc::new(move |ch, payload| {
                tx_sent.lock().unwrap().push((ch, payload));
            }),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while sent.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        drop(injector);

        let packets = sent.lock().unwrap();
        assert!(packets.len() >= 2);
        // [MS-RDPEAI] 2.2.2.5 MSG_SNDIN_DATA_INCOMING (0x05) precedes
        // [MS-RDPEAI] 2.2.2.6 MSG_SNDIN_DATA (0x06) + PCM payload.
        assert_eq!(packets[0], (42, vec![0x05]));
        assert_eq!(packets[1].0, 42);
        assert_eq!(packets[1].1[0], 0x06);
        assert_eq!(&packets[1].1[1..], tone.as_slice());
    }

    #[test]
    fn ring_fills_silence_and_fades_out_cleanly_without_overflowing() {
        let fmt = AudioInputFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            block_align: 4,
            frames_per_packet: 480,
        };
        let mut ring = AudioRing::default();
        ring.configure(fmt);

        // Initially silent.
        let silent = ring.pull(fmt.packet_bytes());
        assert_eq!(silent.len(), 1920);
        assert!(silent.iter().all(|&b| b == 0));

        // Push 1 packet of constant signal, pull it back identically.
        let mut tone = Vec::with_capacity(1920);
        for _ in 0..480 {
            tone.extend_from_slice(&10_000i16.to_le_bytes());
            tone.extend_from_slice(&10_000i16.to_le_bytes());
        }
        ring.push(&tone);
        assert_eq!(ring.pull(1920), tone);

        // Next pull fades smoothly to zero, and the one after is pure silence.
        let fade = ring.pull(1920);
        let first = i16::from_le_bytes([fade[0], fade[1]]);
        let tail = i16::from_le_bytes([fade[1918], fade[1919]]);
        assert!(first > 0 && first < 10_000);
        assert_eq!(tail, 0);
        assert!(ring.pull(1920).iter().all(|&b| b == 0));

        // Downmix 48k stereo -> 48k mono preserves amplitude.
        let mono_fmt = AudioInputFormat {
            channels: 1,
            block_align: 2,
            ..fmt
        };
        let mono = convert_stereo_48k_pcm(&tone, mono_fmt);
        assert_eq!(mono.len(), 960);
        assert_eq!(i16::from_le_bytes([mono[0], mono[1]]), 10_000);
    }
}
