//! One decoder on its own MTA. The viewer only submits when the prior result
//! has been consumed. Attachment changes invalidate both queued and running work.
use crate::frame_queue::{FrameQueue, QueuedFrame};
use anyhow::{Context, Result, ensure};
use anyremote_session::{ViewTarget, media::VideoHeader};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, DecodedFrame, Decoder, DecoderBackend, DecoderOptions, EncodedFrame,
    Error as VideoError, ErrorKind, FrameTiming, StreamDescription, VideoCodec, Wait,
};
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, E_NOTIMPL},
        Graphics::{
            Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_ERROR_UNSUPPORTED, IDXGIDevice,
            },
        },
        Media::MediaFoundation::MF_E_UNSUPPORTED_D3D_TYPE,
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    },
    core::Interface,
};

pub(crate) struct Decoded {
    pub header: VideoHeader,
    pub image: Image,
    pub decode_us: u128,
    pub h264_bytes: usize,
    pub alpha_bytes: usize,
}

struct State {
    generation: u64,
    cancellation: Cancellation,
    busy: bool,
    busy_since: Option<Instant>,
    route: Option<(u64, ViewTarget)>,
    paused: bool,
    frame_signal: u64,
    jobs: Vec<QueuedFrame>,
    result: Option<Result<Decoded>>,
    stopped: bool,
    failure: Option<String>,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
}

pub(crate) struct DecodeWorker {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl DecodeWorker {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        device: Arc<Device>,
        options: DecoderOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Self::new_with_queue(device, options, None, wake)
    }

    pub fn new_with_queue(
        device: Arc<Device>,
        options: DecoderOptions,
        frames: Option<Arc<Mutex<FrameQueue>>>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 1,
                cancellation: Cancellation::new()?,
                busy: false,
                busy_since: None,
                route: None,
                paused: false,
                frame_signal: 0,
                jobs: Vec::new(),
                result: None,
                stopped: false,
                failure: None,
            }),
            work: Condvar::new(),
        });
        let queue = shared.clone();
        let worker = thread::Builder::new()
            .name("anyremote-video-decode".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::run(&queue, device, options, frames, &*wake)
                }));
                let failure = match result {
                    Ok(Ok(())) => return,
                    Ok(Err(error)) => format!("{error:#}"),
                    Err(_) => "video decoder thread panicked".to_owned(),
                };
                queue.state.lock().expect("decoder queue poisoned").failure = Some(failure);
                wake();
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Direct lock-free-compatible trigger invoked by the network media reader
    /// thread so incoming video frames start decoding without hopping through
    /// the GUI message loop first.
    pub fn trigger(&self) -> Arc<dyn Fn() + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        Arc::new(move || {
            let mut state = shared.state.lock().expect("decoder queue poisoned");
            state.frame_signal = state.frame_signal.wrapping_add(1);
            shared.work.notify_one();
        })
    }

    pub fn set_route(&self, attachment: u64, target: ViewTarget) {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        let next = Some((attachment, target));
        if state.route != next {
            state.route = next;
            state.frame_signal = state.frame_signal.wrapping_add(1);
            self.shared.work.notify_one();
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        if state.paused != paused {
            state.paused = paused;
            if !paused {
                state.frame_signal = state.frame_signal.wrapping_add(1);
                self.shared.work.notify_one();
            }
        }
    }

    pub fn has_result(&self) -> bool {
        let state = self.shared.state.lock().expect("decoder queue poisoned");
        state.result.is_some() || state.failure.is_some()
    }

    pub fn wake_routed(&self) {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        if state.route.is_some() && !state.paused {
            state.frame_signal = state.frame_signal.wrapping_add(1);
            self.shared.work.notify_one();
        }
    }

    pub fn is_routed(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("decoder queue poisoned")
            .route
            .is_some()
    }

    fn run(
        shared: &Shared,
        device: Arc<Device>,
        options: DecoderOptions,
        frames: Option<Arc<Mutex<FrameQueue>>>,
        wake: &dyn Fn(),
    ) -> Result<()> {
        // SAFETY: the new worker owns this MTA and drops all its MF objects first.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // SAFETY: balances the successful initialization on this worker.
                unsafe {
                    CoUninitialize();
                }
            }
        }
        let _apartment = Apartment;
        crate::log_diagnostic(&format!(
            "video decoder worker started: adapter={} requested={:?}",
            adapter_name(&device),
            options.backend
        ));
        let mut monitor = std::env::var_os("ANYREMOTE_GREEN_MONITOR")
            .is_some()
            .then(|| GreenFrameMonitor::new(device.clone()))
            .flatten();
        let mut logged_backend = false;
        let mut decoder = PlaybackDecoder::new(device, options.clone());
        let mut generation = 0;
        let mut seen_signal = 0u64;
        loop {
            let state = shared.state.lock().expect("decoder queue poisoned");
            let mut state = shared
                .work
                .wait_while(state, |s| {
                    let can_pull = frames.is_some()
                        && s.result.is_none()
                        && !s.paused
                        && s.route.is_some()
                        && s.frame_signal != seen_signal;
                    !s.stopped && s.generation == generation && s.jobs.is_empty() && !can_pull
                })
                .expect("decoder queue poisoned");
            if state.stopped {
                return Ok(());
            }
            let next = state.generation;
            let mut jobs = std::mem::take(&mut state.jobs);
            let cancellation = state.cancellation.clone();
            let route = state.route;
            let can_pull = frames.is_some()
                && jobs.is_empty()
                && state.result.is_none()
                && !state.paused
                && route.is_some();
            if can_pull {
                seen_signal = state.frame_signal;
            }
            drop(state);
            if next != generation {
                // A fresh attachment may reuse the old stream's sequence numbers.
                decoder.codec = None;
                decoder.options.backend = options.backend;
                logged_backend = false;
                generation = next;
            }
            if can_pull
                && let Some(queue) = &frames
                && let Some((attachment, target)) = route
            {
                jobs = queue
                    .lock()
                    .expect("frame queue poisoned")
                    .drain_matching(attachment, target);
                if !jobs.is_empty() {
                    let mut state = shared.state.lock().expect("decoder queue poisoned");
                    if state.stopped || state.generation != generation {
                        continue;
                    }
                    state.busy = true;
                    state.busy_since = Some(Instant::now());
                }
            }
            if jobs.is_empty() {
                continue;
            }
            // Decode superseded intermediate frames in the burst using
            // `decode_discard` (advancing H.264 DPB references without GPU
            // NV12 copy, D3D11 flush, or BGRA8 conversion) and run full decode
            // only on the final frame returned to the GUI.
            let mut latest_result: Option<(Result<Decoded>, Option<Vec<u8>>, bool)> = None;
            let last_idx = jobs.len() - 1;
            for (idx, job) in jobs.into_iter().enumerate() {
                if cancellation.is_cancelled() {
                    latest_result = None;
                    break;
                }
                let keyframe_bytes = (monitor.is_some() && job.frame.header.keyframe)
                    .then(|| job.frame.h264.clone());
                let reset_decoder = job.reset_decoder;
                if idx < last_idx {
                    if let Err(error) = decode_discard(&mut decoder, job, &cancellation) {
                        latest_result = Some((Err(error), keyframe_bytes, reset_decoder));
                        break;
                    }
                    continue;
                }
                let res = decode(&mut decoder, job, &cancellation, monitor.is_none());
                let is_err = res.is_err();
                latest_result = Some((res, keyframe_bytes, reset_decoder));
                if is_err {
                    break;
                }
            }
            let Some((result, keyframe_bytes, reset_decoder)) = latest_result else {
                continue;
            };
            if let Ok(decoded) = &result {
                if !logged_backend {
                    logged_backend = true;
                    crate::log_diagnostic(&format!(
                        "video decoder active: attachment={} backend={} size={}x{}",
                        decoded.header.attachment,
                        decoder
                            .codec
                            .as_ref()
                            .and_then(|c| c.backend_name())
                            .unwrap_or("unknown"),
                        decoded.header.size[0],
                        decoded.header.size[1],
                    ));
                }
                if let Some(monitor) = monitor.as_mut() {
                    monitor.observe(
                        &decoded.image,
                        ClientFrameMeta {
                            header: decoded.header.clone(),
                            reset_decoder,
                            h264_bytes: decoded.h264_bytes,
                            decode_us: decoded.decode_us,
                            backend: decoder
                                .codec
                                .as_ref()
                                .and_then(|c| c.backend_name())
                                .unwrap_or("unknown")
                                .to_owned(),
                            keyframe_h264: keyframe_bytes,
                        },
                    );
                }
            }
            let mut state = shared.state.lock().expect("decoder queue poisoned");
            if state.generation == generation && !state.stopped {
                state.result = Some(result);
                state.busy = false;
                state.busy_since = None;
                drop(state);
                wake();
            }
        }
    }

    pub fn available(&self) -> bool {
        let state = self.shared.state.lock().expect("decoder queue poisoned");
        !state.busy && state.result.is_none()
    }

    pub fn busy_ms(&self) -> Option<u64> {
        self.shared
            .state
            .lock()
            .expect("decoder queue poisoned")
            .busy_since
            .map(|since| since.elapsed().as_millis() as u64)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn submit(&self, job: QueuedFrame) -> Result<()> {
        self.submit_batch(vec![job])
    }

    pub fn submit_batch(&self, jobs: Vec<QueuedFrame>) -> Result<()> {
        ensure!(!jobs.is_empty(), "empty video decode batch");
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        ensure!(
            !state.busy && state.result.is_none() && !state.stopped,
            "video decoder unavailable"
        );
        state.jobs = jobs;
        state.busy = true;
        state.busy_since = Some(Instant::now());
        self.shared.work.notify_one();
        Ok(())
    }

    pub fn take(&self) -> Result<Option<Result<Decoded>>> {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        if let Some(failure) = &state.failure {
            anyhow::bail!("{failure}");
        }
        let result = state.result.take();
        if matches!(result, Some(Ok(_))) {
            // Immediately wake the decoder thread so Decode(N+1) overlaps with
            // Present(N) on the GUI thread. On Err, let VideoView reconcile
            // FrameQueue recovery before pulling any already-queued IDR.
            if state.route.is_some() && !state.paused {
                state.frame_signal = state.frame_signal.wrapping_add(1);
                self.shared.work.notify_one();
            }
        }
        Ok(result)
    }

    pub fn clear(&self) -> Result<()> {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        let next = Cancellation::new()?;
        state.cancellation.cancel()?;
        state.generation = state.generation.wrapping_add(1);
        state.cancellation = next;
        state.busy = false;
        state.busy_since = None;
        state.route = None;
        state.paused = false;
        state.jobs.clear();
        state.result = None;
        self.shared.work.notify_one();
        Ok(())
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().expect("decoder queue poisoned");
            state.stopped = true;
            let _ = state.cancellation.cancel();
            self.shared.work.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct PlaybackDecoder {
    device: Arc<Device>,
    options: DecoderOptions,
    codec: Option<Decoder>,
}

impl PlaybackDecoder {
    fn new(device: Arc<Device>, options: DecoderOptions) -> Self {
        Self {
            device,
            options,
            codec: None,
        }
    }

    fn codec(&mut self) -> Result<&mut Decoder> {
        if self.codec.is_none() {
            self.codec = Some(Decoder::new(self.device.clone(), self.options.clone())?);
        }
        Ok(self.codec.as_mut().expect("decoder initialized"))
    }

    fn decode(
        &mut self,
        packet: &EncodedFrame,
        wait: Wait<'_>,
        reset: bool,
        preserve_nv12: bool,
    ) -> Result<DecodedFrame> {
        let decoder = self.codec()?;
        if reset {
            decoder.reset();
        }
        let outcome = if preserve_nv12 {
            decoder.decode_native(packet, wait)
        } else {
            decoder.decode(packet, wait)
        };
        match outcome {
            Ok(frame) => Ok(frame),
            Err(error) => self.try_software(error, packet, wait, preserve_nv12),
        }
    }

    fn decode_discard(&mut self, packet: &EncodedFrame, wait: Wait<'_>, reset: bool) -> Result<()> {
        let decoder = self.codec()?;
        if reset {
            decoder.reset();
        }
        match decoder.decode_discard(packet, wait) {
            Ok(()) => Ok(()),
            Err(error) => self.try_software_discard(error, packet, wait),
        }
    }

    fn try_software_discard(
        &mut self,
        error: VideoError,
        packet: &EncodedFrame,
        wait: Wait<'_>,
    ) -> Result<()> {
        if self.options.backend != DecoderBackend::D3d11
            || !unsupported_surface(&error)
            || wait.cancellation.is_cancelled()
            || Instant::now() >= wait.deadline
        {
            return Err(error.into());
        }
        self.codec = None;
        self.options.backend = DecoderBackend::Software;
        crate::log_diagnostic(&format!(
            "Mapped video uses software H.264 decoding on the same display device: {error}"
        ));
        if !packet.is_keyframe() {
            return Err(error.into());
        }
        self.codec()?.decode_discard(packet, wait).with_context(|| {
            format!("software H.264 fallback after D3D11 decoding failed ({error})")
        })
    }

    fn try_software(
        &mut self,
        error: VideoError,
        packet: &EncodedFrame,
        wait: Wait<'_>,
        preserve_nv12: bool,
    ) -> Result<DecodedFrame> {
        if self.options.backend != DecoderBackend::D3d11
            || !unsupported_surface(&error)
            || wait.cancellation.is_cancelled()
            || Instant::now() >= wait.deadline
        {
            return Err(error.into());
        }
        // The MFT negotiates its manager on the first IDR; successful shell
        // creation alone says nothing about the availability of DXGI output.
        self.codec = None;
        self.options.backend = DecoderBackend::Software;
        crate::log_diagnostic(&format!(
            "Mapped video uses software H.264 decoding on the same display device: {error}"
        ));
        if !packet.is_keyframe() {
            // Recovery requests a fresh IDR before the new reference chain starts.
            return Err(error.into());
        }
        let codec = self.codec()?;
        let outcome = if preserve_nv12 {
            codec.decode_native(packet, wait)
        } else {
            codec.decode(packet, wait)
        };
        outcome.with_context(|| {
            format!("software H.264 fallback after D3D11 decoding failed ({error})")
        })
    }
}

fn unsupported_surface(error: &VideoError) -> bool {
    error.kind() == ErrorKind::Platform
        && error.hresult().is_some_and(|code| {
            [
                E_NOINTERFACE,
                E_NOTIMPL,
                DXGI_ERROR_UNSUPPORTED,
                MF_E_UNSUPPORTED_D3D_TYPE,
            ]
            .iter()
            .any(|hr| hr.0 == code)
        })
}

fn to_video_codec(codec: anyremote_session::media::VideoCodec) -> VideoCodec {
    match codec {
        anyremote_session::media::VideoCodec::H264 => VideoCodec::H264,
        anyremote_session::media::VideoCodec::Hevc => VideoCodec::Hevc,
    }
}

/// Marker error indicating that an HEVC access unit failed to decode on this
/// device so the client can transparently downgrade the session to H.264.
#[derive(Debug)]
pub(crate) struct HevcDecodeError;

impl std::fmt::Display for HevcDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HEVC decode failed; downgrading to H.264")
    }
}

impl std::error::Error for HevcDecodeError {}

/// Only downgrade HEVC -> H.264 on a genuine native MFT/DXVA codec failure
/// while decoding a valid HEVC keyframe — never on transient stream-sync
/// states (`MissingKeyframe`, `StaleFrame`, `Cancelled`, `Deadline`) caused by
/// window resizes or popup topology transitions.
fn is_hevc_platform_keyframe_failure(
    codec: VideoCodec,
    keyframe: bool,
    error: &anyhow::Error,
) -> bool {
    codec == VideoCodec::Hevc
        && keyframe
        && error
            .downcast_ref::<VideoError>()
            .is_some_and(|err| matches!(err.kind(), ErrorKind::Platform | ErrorKind::ResetRequired))
}

fn decode_discard(
    decoder: &mut PlaybackDecoder,
    queued: QueuedFrame,
    cancellation: &Cancellation,
) -> Result<()> {
    let frame = queued.frame;
    let header = frame.header;
    let codec = to_video_codec(header.codec);
    let packet = EncodedFrame::from_parts_with_codec(
        StreamDescription {
            stream_id: header.stream_id,
            generation: header.generation,
            size: header.size,
        },
        codec,
        header.sequence,
        FrameTiming {
            timestamp_100ns: header.timestamp_100ns,
            duration_100ns: header.duration_100ns,
        },
        header.frame_rate,
        frame.h264,
        frame.alpha.map_or(AlphaPlane::Opaque, AlphaPlane::Full),
    )?;
    let start = Instant::now();
    let is_keyframe = packet.is_keyframe();
    decoder
        .decode_discard(
            &packet,
            Wait {
                deadline: start + Duration::from_secs(2),
                cancellation,
            },
            queued.reset_decoder,
        )
        .map_err(|err| {
            if is_hevc_platform_keyframe_failure(codec, is_keyframe, &err) {
                err.context(HevcDecodeError)
            } else {
                err
            }
        })
}

fn decode(
    decoder: &mut PlaybackDecoder,
    queued: QueuedFrame,
    cancellation: &Cancellation,
    preserve_nv12: bool,
) -> Result<Decoded> {
    let frame = queued.frame;
    let header = frame.header;
    let codec = to_video_codec(header.codec);
    let h264_bytes = frame.h264.len();
    let alpha_bytes = frame.alpha.as_ref().map_or(0, Vec::len);
    let packet = EncodedFrame::from_parts_with_codec(
        StreamDescription {
            stream_id: header.stream_id,
            generation: header.generation,
            size: header.size,
        },
        codec,
        header.sequence,
        FrameTiming {
            timestamp_100ns: header.timestamp_100ns,
            duration_100ns: header.duration_100ns,
        },
        header.frame_rate,
        frame.h264,
        frame.alpha.map_or(AlphaPlane::Opaque, AlphaPlane::Full),
    )?;
    let start = Instant::now();
    let is_keyframe = packet.is_keyframe();
    let decoded = decoder
        .decode(
            &packet,
            Wait {
                deadline: start + Duration::from_secs(2),
                cancellation,
            },
            queued.reset_decoder,
            preserve_nv12,
        )
        .map_err(|err| {
            if is_hevc_platform_keyframe_failure(codec, is_keyframe, &err) {
                err.context(HevcDecodeError)
            } else {
                err
            }
        })?;
    Ok(Decoded {
        header,
        image: decoded.into_image(),
        decode_us: start.elapsed().as_micros(),
        h264_bytes,
        alpha_bytes,
    })
}

fn adapter_name(device: &Device) -> String {
    let Ok(dxgi) = device.raw().cast::<IDXGIDevice>() else {
        return "unknown".to_owned();
    };
    // SAFETY: read-only adapter descriptor query on a live DXGI device.
    let Ok(desc) = (unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }) else {
        return "unknown".to_owned();
    };
    let end = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    format!(
        "{} (0x{:04x}:0x{:04x})",
        String::from_utf16_lossy(&desc.Description[..end]),
        desc.VendorId,
        desc.DeviceId
    )
}

fn is_nv12_zero_green(bgra: [u8; 4]) -> bool {
    let [b, g, r, _] = bgra;
    g >= 50 && g > r.saturating_add(35) && g > b.saturating_add(35)
}

struct ClientFrameMeta {
    header: VideoHeader,
    reset_decoder: bool,
    h264_bytes: usize,
    decode_us: u128,
    backend: String,
    keyframe_h264: Option<Vec<u8>>,
}

struct GreenSlot {
    staging: ID3D11Texture2D,
    meta: Option<ClientFrameMeta>,
}

/// Zero-stall 4-slot ring sampling 5 pixels (20 bytes) per decoded frame using
/// `D3D11_MAP_FLAG_DO_NOT_WAIT` so a transient solid-green flash is captured
/// forensically with zero GPU synchronization overhead on normal frames.
struct GreenFrameMonitor {
    device: Arc<Device>,
    slots: Vec<GreenSlot>,
    cursor: usize,
    last_log: Option<Instant>,
}

impl GreenFrameMonitor {
    fn new(device: Arc<Device>) -> Option<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 5,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut slots = Vec::with_capacity(4);
        for _ in 0..4 {
            let mut tex = None;
            // SAFETY: valid 5x1 staging texture descriptor on live D3D11 device.
            if unsafe { device.raw().CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
                return None;
            }
            slots.push(GreenSlot {
                staging: tex?,
                meta: None,
            });
        }
        Some(Self {
            device,
            slots,
            cursor: 0,
            last_log: None,
        })
    }

    fn observe(&mut self, image: &Image, meta: ClientFrameMeta) {
        let [w, h] = image.size();
        if w < 8 || h < 8 {
            return;
        }
        let idx = self.cursor;
        self.cursor = (self.cursor + 1) % self.slots.len();

        // Check the oldest slot without ever blocking the GPU.
        if let Some(old_meta) = self.slots[idx].meta.take() {
            let staging = &self.slots[idx].staging;
            let samples = self.device.with_context(|c| {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: non-blocking map on owned 5x1 BGRA8 staging texture, paired with Unmap.
                unsafe {
                    if c.Map(
                        staging,
                        0,
                        D3D11_MAP_READ,
                        D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                        Some(&mut mapped),
                    )
                    .is_err()
                    {
                        return None;
                    }
                    let out = if !mapped.pData.is_null() && mapped.RowPitch >= 20 {
                        let ptr = mapped.pData.cast::<u8>();
                        let mut px = [[0u8; 4]; 5];
                        for (i, slot) in px.iter_mut().enumerate() {
                            *slot = *ptr.add(i * 4).cast::<[u8; 4]>();
                        }
                        Some(px)
                    } else {
                        None
                    };
                    c.Unmap(staging, 0);
                    out
                }
            });
            if let Some(samples) = samples
                && samples.iter().all(|&px| is_nv12_zero_green(px))
                && self
                    .last_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                self.last_log = Some(Instant::now());
                let sw_note = old_meta
                    .keyframe_h264
                    .as_deref()
                    .map(|bytes| software_redecode_check(&self.device, &old_meta.header, bytes))
                    .unwrap_or_else(|| "non-keyframe".to_owned());
                crate::log_diagnostic(&format!(
                    "GREEN FRAME DETECTED on client decode: attachment={} gen={} seq={} key={} reset={} size={}x{} h264={}B decode_us={} backend={} samples={:?} sw_check={}",
                    old_meta.header.attachment,
                    old_meta.header.generation,
                    old_meta.header.sequence,
                    old_meta.header.keyframe,
                    old_meta.reset_decoder,
                    old_meta.header.size[0],
                    old_meta.header.size[1],
                    old_meta.h264_bytes,
                    old_meta.decode_us,
                    old_meta.backend,
                    samples,
                    sw_note,
                ));
            }
        }

        let [ox, oy] = image.origin();
        let pts = [
            [ox + w / 4, oy + h / 4],
            [ox + (w * 3) / 4, oy + h / 4],
            [ox + w / 2, oy + h / 2],
            [ox + w / 4, oy + (h * 3) / 4],
            [ox + (w * 3) / 4, oy + (h * 3) / 4],
        ];
        let staging = &self.slots[idx].staging;
        self.device.with_context(|c| {
            for (i, [x, y]) in pts.into_iter().enumerate() {
                let src_box = D3D11_BOX {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                    front: 0,
                    back: 1,
                };
                // SAFETY: 1x1 in-bounds BGRA8 copy into owned 5x1 staging texture.
                unsafe {
                    c.CopySubresourceRegion(
                        staging,
                        0,
                        i as u32,
                        0,
                        0,
                        image.texture(),
                        image.subresource(),
                        Some(&src_box),
                    );
                }
            }
        });
        self.slots[idx].meta = Some(meta);
    }
}

fn software_redecode_check(device: &Arc<Device>, header: &VideoHeader, h264: &[u8]) -> String {
    let run = || -> Result<String> {
        let packet = EncodedFrame::from_parts(
            StreamDescription {
                stream_id: header.stream_id,
                generation: header.generation,
                size: header.size,
            },
            header.sequence,
            FrameTiming {
                timestamp_100ns: header.timestamp_100ns,
                duration_100ns: header.duration_100ns,
            },
            header.frame_rate,
            h264.to_vec(),
            AlphaPlane::Opaque,
        )?;
        let cancel = Cancellation::new()?;
        let mut sw = Decoder::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
        )?;
        let decoded = sw.decode(
            &packet,
            Wait {
                deadline: Instant::now() + Duration::from_secs(2),
                cancellation: &cancel,
            },
        )?;
        let bytes = decoded.image().readback()?;
        let [w, h] = header.size;
        let pts = [
            [w / 4, h / 4],
            [(w * 3) / 4, h / 4],
            [w / 2, h / 2],
            [w / 4, (h * 3) / 4],
            [(w * 3) / 4, (h * 3) / 4],
        ];
        let mut samples = [[0u8; 4]; 5];
        for (i, [x, y]) in pts.into_iter().enumerate() {
            let o = ((y * w + x) * 4) as usize;
            samples[i].copy_from_slice(&bytes[o..o + 4]);
        }
        let all_green = samples.iter().all(|&px| is_nv12_zero_green(px));
        Ok(format!("sw_green={all_green} sw_samples={samples:?}"))
    };
    run().unwrap_or_else(|e| format!("sw_err={e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::media::VideoFrame;
    use anyremote_windows_graphics::{DevicePolicy, PixelFormat};
    use anyremote_windows_video::{DecoderBackend, Encoder, EncoderBackend, EncoderOptions};
    use std::sync::mpsc;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    // The test holds the device context required for color conversion. Wait
    // only for the MTA to claim the job, which happens before it uses D3D.
    fn submit_in_flight(worker: &DecodeWorker, job: QueuedFrame) -> Result<Cancellation> {
        worker.submit(job)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = worker.shared.state.lock().unwrap();
            if state.jobs.is_empty() {
                match &state.result {
                    Some(Err(error)) => {
                        anyhow::bail!("decoder failed before retirement: {error:#}")
                    }
                    Some(Ok(_)) => anyhow::bail!("decoder finished while the D3D context was held"),
                    None => {}
                }
                return Ok(state.cancellation.clone());
            }
            drop(state);
            ensure!(Instant::now() < deadline, "decoder did not claim job");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn fixture_frames(source: Arc<Device>) -> Result<[EncodedFrame; 2]> {
        let size = [100, 100];
        let image = source.upload(
            PixelFormat::Bgra8,
            size,
            &[32, 64, 96, 255].repeat(100 * 100),
            400,
        )?;
        let mut encoder = Encoder::new(
            source,
            StreamDescription {
                stream_id: 10,
                generation: 1,
                size,
            },
            EncoderOptions {
                backend: EncoderBackend::Software,
                ..Default::default()
            },
        )?;
        let cancellation = Cancellation::new()?;
        let mut encode = |timestamp_100ns| {
            encoder.encode(
                &image,
                FrameTiming {
                    timestamp_100ns,
                    duration_100ns: 166667,
                },
                Wait {
                    deadline: Instant::now() + Duration::from_secs(5),
                    cancellation: &cancellation,
                },
            )
        };
        Ok([encode(0)?, encode(166667)?])
    }

    #[test]
    fn unsupported_dxgi_negotiation_replays_the_idr_on_the_shared_device_and_keeps_the_chain()
    -> Result<()> {
        let device = Device::new(DevicePolicy::Warp)?;
        let [idr, delta] = fixture_frames(device.clone())?;
        assert!(idr.is_keyframe());
        assert!(!delta.is_keyframe());
        let cancellation = Cancellation::new()?;
        let wait = Wait {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancellation,
        };
        let unsupported = || {
            VideoError::from(anyhow::Error::from(windows::core::Error::from_hresult(
                E_NOINTERFACE,
            )))
        };
        let mut decoder = PlaybackDecoder::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::D3d11,
                ..Default::default()
            },
        );
        let denied = VideoError::from(anyhow::Error::from(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_ACCESSDENIED,
        )));
        assert!(decoder.try_software(denied, &idr, wait, false).is_err());
        assert_eq!(decoder.options.backend, DecoderBackend::D3d11);
        let cancelled = Cancellation::new()?;
        cancelled.cancel()?;
        assert!(
            decoder
                .try_software(
                    unsupported(),
                    &idr,
                    Wait {
                        cancellation: &cancelled,
                        ..wait
                    },
                    false,
                )
                .is_err()
        );
        assert_eq!(decoder.options.backend, DecoderBackend::D3d11);

        let decoded = decoder.try_software(unsupported(), &idr, wait, false)?;
        assert_eq!(decoder.options.backend, DecoderBackend::Software);
        assert!(Arc::ptr_eq(decoded.image().device(), &device));
        for (actual, expected) in decoded.image().readback()?[..4]
            .iter()
            .zip([32, 64, 96, 255])
        {
            assert!(actual.abs_diff(expected) <= 6);
        }
        // A native error on an already software decoder cannot trigger another fallback.
        assert!(
            decoder
                .try_software(unsupported(), &idr, wait, false)
                .is_err()
        );
        assert_eq!(
            decoder.decode(&delta, wait, false, false)?.sequence(),
            delta.sequence()
        );

        // A failed inter frame cannot bootstrap a new codec. Recover only on IDR.
        let mut interrupted = PlaybackDecoder::new(
            device,
            DecoderOptions {
                backend: DecoderBackend::D3d11,
                ..Default::default()
            },
        );
        assert!(
            interrupted
                .try_software(unsupported(), &delta, wait, false)
                .is_err()
        );
        assert!(interrupted.codec.is_none());
        assert_eq!(
            interrupted.decode(&idr, wait, true, false)?.sequence(),
            idr.sequence()
        );
        Ok(())
    }

    #[test]
    fn sta_submits_without_waiting_and_never_receives_the_retired_image() -> Result<()> {
        let device = Device::new(DevicePolicy::Warp)?;
        let source = device.clone();
        let [packet, _] = thread::spawn(move || fixture_frames(source))
            .join()
            .expect("fixture encoder panicked")?;
        // SAFETY: this test initializes COM on its own thread and balances it below.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        struct Sta;
        impl Drop for Sta {
            fn drop(&mut self) {
                // SAFETY: balances successful STA initialization on the same test thread.
                unsafe {
                    CoUninitialize();
                }
            }
        }
        let _sta = Sta;
        let (wake, completed) = mpsc::channel();
        let mut worker = DecodeWorker::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )?;
        let job = |id| {
            let mut header = crate::test_support::header(id, 1);
            header.attachment = id;
            header.sequence = packet.sequence();
            header.frame_rate = packet.frame_rate();
            header.timestamp_100ns = packet.timing().timestamp_100ns;
            header.duration_100ns = packet.timing().duration_100ns;
            QueuedFrame {
                reset_decoder: true,
                frame: VideoFrame {
                    header,
                    h264: packet.data().to_vec(),
                    alpha: None,
                },
            }
        };
        device.with_context(|_| -> Result<()> {
            let cancellation = submit_in_flight(&worker, job(1))?;
            assert!(worker.submit(job(2)).is_err());
            worker.clear()?;
            assert!(cancellation.is_cancelled());
            worker.submit(job(2))?;
            assert!(worker.take()?.is_none());
            assert!(!worker.available());
            Ok(())
        })?;
        completed.recv_timeout(Duration::from_secs(10))?;
        let decoded = worker.take()?.expect("decoder wake without a result")?;
        assert!(worker.available());
        assert_eq!(decoded.header.attachment, 2);
        assert!(Arc::ptr_eq(decoded.image.device(), &device));
        let bgra = if decoded.image.format() == PixelFormat::Nv12 {
            anyremote_windows_graphics::ColorConverter::new(device.clone())?
                .to_bgra(&decoded.image)?
                .crop([0, 0], decoded.header.size)?
        } else {
            decoded.image.clone()
        };
        let pixels = bgra.readback()?;
        for (actual, expected) in pixels[..4].iter().zip([32, 64, 96, 255]) {
            assert!(actual.abs_diff(expected) <= 6);
        }
        // Closing a Carbon mapping drops its worker. Join after releasing
        // the test's D3D gate so the native decode can finish unwinding.
        let retiring = worker.worker.take().unwrap();
        device.with_context(|_| -> Result<()> {
            let mut next_frame = job(2);
            next_frame.frame.header.sequence += 1;
            next_frame.frame.header.timestamp_100ns += next_frame.frame.header.duration_100ns;
            let cancellation = submit_in_flight(&worker, next_frame)?;
            drop(worker);
            assert!(cancellation.is_cancelled());
            Ok(())
        })?;
        retiring.join().expect("decoder thread panicked");
        assert_eq!(completed.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        Ok(())
    }

    #[test]
    fn submit_batch_decodes_reference_chain_and_returns_only_latest_frame() -> Result<()> {
        let device = Device::new(DevicePolicy::Warp)?;
        let source = device.clone();
        let [idr, delta] = thread::spawn(move || fixture_frames(source))
            .join()
            .expect("fixture encoder panicked")?;
        let (wake, completed) = mpsc::channel();
        let worker = DecodeWorker::new(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )?;
        let to_job = |packet: &EncodedFrame, mapping_id: u64, reset_decoder: bool| {
            let mut header = crate::test_support::header(mapping_id, 1);
            header.attachment = 1;
            header.stream_id = packet.description().stream_id;
            header.generation = packet.description().generation;
            header.size = packet.description().size;
            header.sequence = packet.sequence();
            header.frame_rate = packet.frame_rate();
            header.timestamp_100ns = packet.timing().timestamp_100ns;
            header.duration_100ns = packet.timing().duration_100ns;
            header.keyframe = packet.is_keyframe();
            QueuedFrame {
                reset_decoder,
                frame: VideoFrame {
                    header,
                    h264: packet.data().to_vec(),
                    alpha: None,
                },
            }
        };
        worker.submit_batch(vec![to_job(&idr, 1, true), to_job(&delta, 2, false)])?;
        completed.recv_timeout(Duration::from_secs(10))?;
        let decoded = worker.take()?.expect("decoder wake without batch result")?;
        assert!(worker.available());
        // Only the final frame in the burst is returned for presentation, and
        // its reference chain decoded cleanly through the preceding IDR.
        assert_eq!(decoded.header.mapping_id, 2);
        assert_eq!(decoded.header.sequence, delta.sequence());
        let bgra = if decoded.image.format() == PixelFormat::Nv12 {
            anyremote_windows_graphics::ColorConverter::new(device.clone())?
                .to_bgra(&decoded.image)?
                .crop([0, 0], decoded.header.size)?
        } else {
            decoded.image.clone()
        };
        let pixels = bgra.readback()?;
        for (actual, expected) in pixels[..4].iter().zip([32, 64, 96, 255]) {
            assert!(actual.abs_diff(expected) <= 6);
        }
        assert_eq!(completed.try_recv(), Err(mpsc::TryRecvError::Empty));
        Ok(())
    }

    #[test]
    fn direct_queue_route_wakes_decoder_without_gui_hop_and_pipelines_next_frame() -> Result<()> {
        let device = Device::new(DevicePolicy::Warp)?;
        let source = device.clone();
        let [idr, delta] = thread::spawn(move || fixture_frames(source))
            .join()
            .expect("fixture encoder panicked")?;
        let frames = Arc::new(Mutex::new(FrameQueue::new()));
        let routes = crate::frame_queue::FrameRoutes::default();
        let (wake, completed) = mpsc::channel();
        let worker = DecodeWorker::new_with_queue(
            device.clone(),
            DecoderOptions {
                backend: DecoderBackend::Software,
                ..Default::default()
            },
            Some(frames.clone()),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        )?;
        let target = ViewTarget::Window {
            app_id: 1,
            window_id: 20,
        };
        worker.set_route(1, target);
        routes.bind_with_trigger(1, target, frames.clone(), Some(worker.trigger()));
        // Drain the initial bind recovery notice (normally consumed by VideoView::frame).
        let _ = frames.lock().unwrap().notice();

        let to_frame = |packet: &EncodedFrame, mapping_id: u64| {
            let mut header = crate::test_support::header(mapping_id, 1);
            header.attachment = 1;
            header.stream_id = packet.description().stream_id;
            header.generation = packet.description().generation;
            header.size = packet.description().size;
            header.sequence = packet.sequence();
            header.frame_rate = packet.frame_rate();
            header.timestamp_100ns = packet.timing().timestamp_100ns;
            header.duration_100ns = packet.timing().duration_100ns;
            header.keyframe = packet.is_keyframe();
            VideoFrame {
                header,
                h264: packet.data().to_vec(),
                alpha: None,
            }
        };

        // Pushing a normal IDR wakes DecodeWorker directly; GUI does NOT need
        // an intermediate wakeup before decode completes.
        assert!(!routes.push(to_frame(&idr, 1)));
        completed.recv_timeout(Duration::from_secs(10))?;

        // Push frame 2 while frame 1 is still unconsumed, then take frame 1:
        // take() must immediately trigger decoding of frame 2 in parallel.
        assert!(!routes.push(to_frame(&delta, 2)));
        let first = worker.take()?.expect("first decoded frame")?;
        assert_eq!(first.header.mapping_id, 1);
        assert_eq!(first.image.format(), PixelFormat::Nv12);

        completed.recv_timeout(Duration::from_secs(10))?;
        let second = worker.take()?.expect("pipelined second decoded frame")?;
        assert_eq!(second.header.mapping_id, 2);
        assert_eq!(second.image.format(), PixelFormat::Nv12);
        Ok(())
    }

    #[test]
    fn hevc_downgrade_triggers_only_on_platform_or_reset_keyframe_failures() {
        let missing_idr = anyhow::Error::new(
            anyremote_windows_video::Decoder::new(
                Device::new(anyremote_windows_graphics::DevicePolicy::Warp).unwrap(),
                DecoderOptions {
                    backend: DecoderBackend::Software,
                    ..Default::default()
                },
            )
            .unwrap()
            .decode(
                &EncodedFrame::from_parts(
                    StreamDescription {
                        stream_id: 1,
                        generation: 1,
                        size: [64, 64],
                    },
                    1,
                    FrameTiming {
                        timestamp_100ns: 0,
                        duration_100ns: 166_667,
                    },
                    [60, 1],
                    vec![0, 0, 1, 0x41, 1],
                    AlphaPlane::Opaque,
                )
                .unwrap(),
                Wait {
                    deadline: Instant::now() + Duration::from_secs(1),
                    cancellation: &Cancellation::new().unwrap(),
                },
            )
            .err()
            .expect("missing keyframe error"),
        );
        // Transient stream sync errors must NEVER downgrade HEVC to H.264.
        assert!(!is_hevc_platform_keyframe_failure(
            VideoCodec::Hevc,
            true,
            &missing_idr
        ));
        assert!(!is_hevc_platform_keyframe_failure(
            VideoCodec::Hevc,
            false,
            &missing_idr
        ));
        // Non-VideoError or H.264 errors must never trigger HEVC downgrade.
        let generic = anyhow::anyhow!("generic error");
        assert!(!is_hevc_platform_keyframe_failure(
            VideoCodec::Hevc,
            true,
            &generic
        ));
        assert!(!is_hevc_platform_keyframe_failure(
            VideoCodec::H264,
            true,
            &generic
        ));
    }
}
