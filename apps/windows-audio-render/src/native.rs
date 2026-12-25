use crate::queue::{FRAME_BYTES, Queue};
use anyhow::{Context, Result, ensure};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::*,
        System::{Com::*, Threading::*},
    },
    core::{Interface, PCWSTR},
};

/// 150 ms shared-mode WASAPI render buffer (in 100 ns units).
const RENDER_BUFFER_100NS: i64 = 1_500_000;
/// Jitter pre-roll accumulated before starting WASAPI from idle (~50 ms at 48 kHz).
const PREBUFFER_FRAMES: usize = 48 * 50;
/// Cap how far ahead we fill WASAPI's own hardware padding (~80 ms at 48 kHz)
/// so playback stays responsive while absorbing 60–80 ms Wi-Fi/Tailscale jitter bursts.
const TARGET_PADDING_FRAMES: u32 = 48 * 80;
/// Keep WASAPI running briefly across transient network jitter instead of
/// Stop/Reset thrashing on every 10 ms underrun; stop only after sustained idle.
const IDLE_STOP_DELAY: Duration = Duration::from_millis(500);

mod watch;

/// Explicit sink. Virtual microphone ingress must supply its locally configured
/// endpoint identity. Opening it can never select the physical speaker.
pub enum Endpoint {
    /// Default multimedia render device, with the user's system processing.
    DefaultSpeaker,
    /// Specific render endpoint, preferring raw PCM for a virtual microphone.
    Explicit(String),
}

pub(super) struct Event(OwnedHandle);
impl Event {
    pub(super) fn new(manual: bool) -> Result<Self> {
        // SAFETY: CreateEventW returns a new owned unnamed event.
        let handle = unsafe { CreateEventW(None, manual, false, None)? };
        // SAFETY: transfer its sole ownership to OwnedHandle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }
    pub(super) fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
    pub(super) fn signal(&self) -> Result<()> {
        // SAFETY: the owned event is live for this call.
        unsafe { SetEvent(self.handle())? };
        Ok(())
    }
}

/// A bounded single-generation PCM sink. Constructing and feeding it does
/// not open any device. Call `run` once on a dedicated worker thread.
pub struct Playback {
    queue: Mutex<Queue>,
    changed: Event,
    cancelled: Event,
    stopped: AtomicBool,
    claimed: AtomicBool,
    rendered: AtomicU64,
}

impl Playback {
    /// Create a fresh, empty generation.
    pub fn new() -> Result<Self> {
        Ok(Self {
            queue: Default::default(),
            changed: Event::new(false)?,
            cancelled: Event::new(true)?,
            stopped: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
            rendered: AtomicU64::new(0),
        })
    }
    /// Queue whole stereo frames. After stop, packets are rejected; allocate a
    /// new sink for any subsequent attachment or generation.
    pub fn push(&self, pcm: &[u8]) -> Result<()> {
        let mut queue = self.queue.lock().unwrap();
        ensure!(
            !self.stopped.load(Ordering::Acquire),
            "playback generation stopped"
        );
        queue.push(pcm)?;
        drop(queue);
        self.changed.signal()
    }
    /// Discard outstanding PCM and interrupt native waits. The owner must
    /// join its worker before reporting that the endpoint has finished cleanup.
    pub fn stop(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        self.queue.lock().unwrap().clear();
        self.cancelled.signal()
    }
    /// Count of frames successfully written to the native render buffer.
    /// Acoustic or loopback observation is a separate measurement.
    pub fn rendered_frames(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }

    fn submit(
        &self,
        free: u32,
        scratch: &mut Vec<u8>,
        write: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<bool> {
        {
            let mut queue = self.queue.lock().unwrap();
            let frames = (free as usize).min(queue.frames());
            if frames == 0 || self.stopped.load(Ordering::Acquire) {
                return Ok(false);
            }
            scratch.resize(frames * FRAME_BYTES, 0);
            queue.fill(scratch);
        }
        write(scratch)?;
        Ok(true)
    }
    /// Open one requested render endpoint on this MTA thread. Invoke `ready`
    /// only after opening and observing it. Device removal or default change
    /// ends the run, leaving any future selection to the owning session.
    pub fn run(&self, endpoint: Endpoint, ready: impl FnOnce()) -> Result<()> {
        ensure!(
            !self.claimed.swap(true, Ordering::AcqRel),
            "playback has already run"
        );
        let result = self.render(endpoint, ready);
        let stopped = self.stop();
        result.and(stopped)
    }

    fn render(&self, endpoint: Endpoint, ready: impl FnOnce()) -> Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let _apt = Apartment::new()?;
        // SAFETY: this render worker owns the MTA and all endpoint interfaces.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? };
        let device = match &endpoint {
            Endpoint::DefaultSpeaker => {
                // SAFETY: requesting only the default multimedia render endpoint.
                unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }?
            }
            Endpoint::Explicit(id) => {
                ensure!(
                    !id.is_empty() && id.len() <= 2048 && !id.contains('\0'),
                    "invalid render endpoint ID"
                );
                let id: Vec<_> = id.encode_utf16().chain(Some(0)).collect();
                // SAFETY: id is NUL-terminated and alive for the synchronous lookup.
                unsafe { enumerator.GetDevice(PCWSTR(id.as_ptr())) }?
            }
        };
        let dir: IMMEndpoint = device.cast()?;
        // SAFETY: read-only query of the selected endpoint's direction.
        let flow = unsafe { dir.GetDataFlow()? };
        ensure!(flow == eRender, "configured endpoint is not a renderer");
        let changed_device = Arc::new(Event::new(true)?);
        let _watch = watch::Watch::new(
            &enumerator,
            &device,
            matches!(endpoint, Endpoint::DefaultSpeaker),
            changed_device.clone(),
        )?;
        let raw = matches!(endpoint, Endpoint::Explicit(_));
        let client = match open(&device, raw) {
            Err(error) if raw && error.code() == AUDCLNT_E_RAW_MODE_UNSUPPORTED => {
                open(&device, false)?
            }
            other => other?,
        };
        let writable = Event::new(false)?;
        // SAFETY: the event and COM interfaces live until after the stream stops.
        let (sink, capacity) = unsafe {
            client.SetEventHandle(writable.handle())?;
            (
                client.GetService::<IAudioRenderClient>()?,
                client.GetBufferSize()?,
            )
        };
        ensure!(capacity > 0, "empty WASAPI render buffer");
        let stream = Stream(client);
        let mut started = false;
        let mut idle_since: Option<Instant> = None;
        let mut scratch = Vec::new();
        let events = [
            self.cancelled.handle(),
            changed_device.handle(),
            self.changed.handle(),
            writable.handle(),
        ];
        if !self.stopped.load(Ordering::Acquire) {
            ready();
        }
        let target_padding = capacity.clamp(1, TARGET_PADDING_FRAMES);
        let prebuffer_frames = PREBUFFER_FRAMES.min(capacity as usize).max(1);
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            // SAFETY: read current padding from our initialized shared-mode stream.
            let padding = unsafe { stream.0.GetCurrentPadding()? };
            let free = capacity
                .checked_sub(padding)
                .context("invalid WASAPI render padding")?;
            let desired_fill = if started {
                target_padding.saturating_sub(padding).min(free)
            } else {
                let queued = self.queue.lock().unwrap().frames();
                if queued >= prebuffer_frames {
                    target_padding.saturating_sub(padding).min(free)
                } else {
                    0
                }
            };
            let submitted = if desired_fill > 0 {
                self.submit(desired_fill, &mut scratch, |data| {
                    let frames = (data.len() / FRAME_BYTES) as u32;
                    // SAFETY: GetBuffer grants the requested whole, interleaved stereo
                    // frames. No other worker uses this stream. Release before Start.
                    unsafe {
                        let pixels = sink.GetBuffer(frames)?;
                        let output =
                            std::slice::from_raw_parts_mut(pixels, frames as usize * FRAME_BYTES);
                        if self.stopped.load(Ordering::Acquire) {
                            sink.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                            return Ok(());
                        }
                        output.copy_from_slice(data);
                        sink.ReleaseBuffer(frames, 0)?;
                        self.rendered
                            .fetch_add(u64::from(frames), Ordering::Relaxed);
                        if !started && !self.stopped.load(Ordering::Acquire) {
                            stream.0.Start()?;
                            started = true;
                        }
                    }
                    Ok(())
                })?
            } else {
                false
            };
            let wait_timeout = if submitted {
                idle_since = None;
                INFINITE
            } else if started && padding == 0 {
                let since = *idle_since.get_or_insert_with(Instant::now);
                let elapsed = since.elapsed();
                if elapsed >= IDLE_STOP_DELAY {
                    // SAFETY: sustained silence with empty queue; stop and reset idle endpoint.
                    unsafe {
                        stream.0.Stop()?;
                        stream.0.Reset()?;
                    }
                    started = false;
                    idle_since = None;
                    INFINITE
                } else {
                    IDLE_STOP_DELAY
                        .saturating_sub(elapsed)
                        .as_millis()
                        .clamp(1, u128::from(u32::MAX - 1)) as u32
                }
            } else {
                idle_since = None;
                INFINITE
            };
            // SAFETY: every handle is owned for this wait; cancellation has priority.
            let wait = unsafe { WaitForMultipleObjects(&events, false, wait_timeout) };
            match wait {
                x if x == WAIT_OBJECT_0 => return Ok(()),
                x if x.0 == WAIT_OBJECT_0.0 + 1 => anyhow::bail!("render endpoint changed"),
                x if x.0 == WAIT_OBJECT_0.0 + 2 || x.0 == WAIT_OBJECT_0.0 + 3 => {}
                x if x == WAIT_TIMEOUT => {}
                _ => anyhow::bail!("render wait failed"),
            }
        }
    }
}

fn open(device: &IMMDevice, raw: bool) -> windows::core::Result<IAudioClient> {
    let props = AudioClientProperties {
        cbSize: size_of::<AudioClientProperties>() as u32,
        bIsOffload: false.into(),
        eCategory: AudioCategory_Other,
        Options: if raw {
            AUDCLNT_STREAMOPTIONS_RAW
        } else {
            AUDCLNT_STREAMOPTIONS_NONE
        },
    };
    let format = WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 192_000,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: initialize a fresh client with local PCM and property descriptors
    // valid for the call; Windows owns any device format conversion.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None)?;
        client
            .cast::<IAudioClient2>()?
            .SetClientProperties(&props)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            RENDER_BUFFER_100NS,
            0,
            &format,
            None,
        )?;
        Ok(client)
    }
}
struct Stream(IAudioClient);
impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: cleanup on the same MTA thread; Reset also discards device padding.
        unsafe {
            let _ = self.0.Stop();
            let _ = self.0.Reset();
        }
    }
}
struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: the current rendering thread balances one initialization in Drop.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: all WASAPI objects have been dropped on the initializing thread.
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};
    #[test]
    fn blocked_native_writer_cannot_delay_revocation_or_accept_additional_pcm() {
        let sink = Arc::new(Playback::new().unwrap());
        sink.push(&[7; 40]).unwrap();
        let (entered, wait) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let writer = sink.clone();
        let worker = thread::spawn(move || {
            writer
                .submit(10, &mut Vec::new(), |_| {
                    entered.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                    Ok(())
                })
                .unwrap()
        });
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        sink.stop().unwrap();
        assert!(sink.push(&[0; 4]).is_err());
        release.send(()).unwrap();
        assert!(worker.join().unwrap());
    }
}
