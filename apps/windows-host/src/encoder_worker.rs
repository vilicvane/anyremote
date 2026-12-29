//! One bounded encoder thread. Native window/input ownership never crosses it.
use crate::{media_ipc::VideoTier, native};
use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaMode, Cancellation, EncodedFrame, Encoder, EncoderBackend, EncoderOptions, FrameTiming,
    StreamDescription, VideoCodec, Wait,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            IDXGIDevice,
        },
    },
    core::Interface,
};

#[cfg(test)]
use anyremote_windows_host::media_policy::{
    ACTIVE_ADAPTIVE_FLOOR_MEAN, ACTIVE_ADAPTIVE_FLOOR_PEAK, ACTIVE_MAX_MEAN_BITRATE,
    ACTIVE_MAX_PEAK_BITRATE, ACTIVE_REFERENCE_MEAN_BITRATE, ACTIVE_REFERENCE_PEAK_BITRATE,
    BACKGROUND_MAX_MEAN_BITRATE, BACKGROUND_MAX_PEAK_BITRATE, BACKGROUND_MIN_MEAN_BITRATE,
    BACKGROUND_MIN_PEAK_BITRATE, BACKGROUND_REFERENCE_MEAN_BITRATE,
    BACKGROUND_REFERENCE_PEAK_BITRATE, HEVC_BITRATE_PCT, OCCLUDED_MAX_MEAN_BITRATE,
    OCCLUDED_MAX_PEAK_BITRATE, OCCLUDED_MIN_MEAN_BITRATE, OCCLUDED_MIN_PEAK_BITRATE,
};
pub(crate) use anyremote_windows_host::media_policy::{
    ACTIVE_MIN_MEAN_BITRATE, ACTIVE_MIN_PEAK_BITRATE, FRAME_DURATION_100NS, FRAME_RATE, GOP_FRAMES,
    MIN_HEVC_DIMENSION, MIN_RATE_SCALE_PCT, bitrate_for_size_codec_scaled,
};

fn to_video_codec(codec: anyremote_session::media::VideoCodec) -> VideoCodec {
    match codec {
        anyremote_session::media::VideoCodec::H264 => VideoCodec::H264,
        anyremote_session::media::VideoCodec::Hevc => VideoCodec::Hevc,
    }
}

#[cfg(test)]
fn bitrate_for_size(size: [u32; 2], tier: VideoTier) -> (u32, u32) {
    bitrate_for_size_scaled(size, tier, 100)
}

#[cfg(test)]
fn bitrate_for_size_scaled(size: [u32; 2], tier: VideoTier, scale_pct: u8) -> (u32, u32) {
    bitrate_for_size_codec_scaled(size, tier, VideoCodec::H264, scale_pct)
}

fn options_for_size(
    base: &EncoderOptions,
    codec: VideoCodec,
    size: [u32; 2],
    alpha: AlphaMode,
    tier: VideoTier,
    rate_scale_pct: u8,
) -> EncoderOptions {
    let (bitrate, peak) = bitrate_for_size_codec_scaled(size, tier, codec, rate_scale_pct);
    EncoderOptions {
        codec,
        bitrate,
        peak_bitrate: Some(peak),
        alpha,
        ..base.clone()
    }
}

pub(crate) struct Job {
    pub attachment: u64,
    pub image: Image,
    pub captured: i64,
    pub keyframe: bool,
    pub idle_settle: bool,
    pub high_quality_background: bool,
    pub preserve_alpha: bool,
    pub video_tier: VideoTier,
    pub video_codec: anyremote_session::media::VideoCodec,
    pub rate_scale_pct: u8,
    pub cancellation: Cancellation,
}

pub(crate) struct Completion {
    pub attachment: u64,
    pub packet: Result<EncodedFrame>,
}

pub(crate) struct EncoderWorker {
    jobs: Option<mpsc::SyncSender<Job>>,
    result: Arc<Mutex<Option<Completion>>>,
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl EncoderWorker {
    pub fn new_supervised(
        device: Arc<Device>,
        software: bool,
        thread_id: u32,
        wake: u32,
        diagnostics: bool,
        notify: impl Fn(u64, bool) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let (jobs, receiver) = mpsc::sync_channel::<Job>(1);
        let result = Arc::new(Mutex::new(None));
        let output = result.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let worker_ended = ended.clone();
        let thread = std::thread::Builder::new()
            .name("anyremote-encoder".into())
            .spawn(move || {
                // Even an initialization error or panic must wake the native actor.
                struct WakeOnExit(u32, u32, Arc<AtomicBool>);
                impl Drop for WakeOnExit {
                    fn drop(&mut self) {
                        self.2.store(true, Ordering::Release);
                        native::wake_thread(self.0, self.1);
                    }
                }
                struct ActiveEncoder {
                    attachment: u64,
                    encoder: Encoder,
                    last_timestamp: i64,
                    alpha: AlphaMode,
                    codec: VideoCodec,
                    bitrate: (u32, u32),
                    /// Lowest mean bitrate applied via live `set_bitrate` since
                    /// this MFT instance was created or reconfigured. NVIDIA
                    /// H.264 MFT shrinks its internal VBV on downward live
                    /// `set_bitrate` but does not expand it back upward until a
                    /// clean `reconfigure()`.
                    lowest_bitrate_since_reconfig: u32,
                }
                let _wake = WakeOnExit(thread_id, wake, worker_ended);
                let _apartment = native::Apartment::new()?;
                let mut green_input_monitor = diagnostics
                    .then(|| HostGreenInputMonitor::new(device.clone()))
                    .flatten();
                let mut current: Option<ActiveEncoder> = None;
                let mut hevc_hardware_failed = false;
                let mut options = EncoderOptions {
                    backend: if software {
                        EncoderBackend::Software
                    } else {
                        EncoderBackend::Hardware
                    },
                    codec: VideoCodec::H264,
                    frame_rate: FRAME_RATE,
                    bitrate: ACTIVE_MIN_MEAN_BITRATE,
                    peak_bitrate: Some(ACTIVE_MIN_PEAK_BITRATE),
                    gop_frames: GOP_FRAMES,
                    alpha: AlphaMode::Opaque,
                    ..Default::default()
                };
                process_jobs(
                    receiver,
                    output,
                    || native::wake_thread(thread_id, wake),
                    |job| {
                        if diagnostics {
                            native::trace("encode_begin", Some(job.attachment));
                        }
                        let packet = (|| -> Result<EncodedFrame> {
                            // Includes encoder initialization and GPU conversion,
                            // which can block outside the codec's cooperative wait.
                            notify(job.attachment, true)?;
                            ensure!(
                                !job.cancellation.is_cancelled(),
                                "attachment retired before encode"
                            );
                            let size = job.image.size();
                            let desired_alpha = if job.preserve_alpha {
                                AlphaMode::Preserve
                            } else {
                                AlphaMode::Opaque
                            };
                            let desired_codec = if !hevc_hardware_failed
                                && options.backend == EncoderBackend::Hardware
                                && to_video_codec(job.video_codec) == VideoCodec::Hevc
                                && size[0] >= MIN_HEVC_DIMENSION
                                && size[1] >= MIN_HEVC_DIMENSION
                            {
                                VideoCodec::Hevc
                            } else {
                                VideoCodec::H264
                            };
                            let effective_tier = if job.high_quality_background
                                && matches!(
                                    job.video_tier,
                                    VideoTier::Background | VideoTier::Occluded
                                )
                            {
                                VideoTier::Active
                            } else {
                                job.video_tier
                            };
                            let sized_options = options_for_size(
                                &options,
                                desired_codec,
                                size,
                                desired_alpha,
                                effective_tier,
                                job.rate_scale_pct,
                            );
                            let mut active_codec = desired_codec;
                            let mut target_bitrate = (
                                sized_options.bitrate,
                                sized_options.peak_bitrate.unwrap_or(sized_options.bitrate),
                            );
                            if current
                                .as_ref()
                                .is_none_or(|active| active.attachment != job.attachment)
                            {
                                let desc = StreamDescription {
                                    stream_id: job.attachment,
                                    generation: 1,
                                    size,
                                };
                                let next = match Encoder::new(
                                    device.clone(),
                                    desc,
                                    sized_options.clone(),
                                ) {
                                    Ok(enc) => enc,
                                    Err(hevc_err) if desired_codec == VideoCodec::Hevc => {
                                        crate::diagnostic!(
                                            "hardware HEVC encoder unavailable for {}x{} ({hevc_err}); falling back to H.264",
                                            size[0],
                                            size[1]
                                        );
                                        hevc_hardware_failed = true;
                                        active_codec = VideoCodec::H264;
                                        let h264_opts = options_for_size(
                                            &options,
                                            VideoCodec::H264,
                                            size,
                                            desired_alpha,
                                            effective_tier,
                                            job.rate_scale_pct,
                                        );
                                        target_bitrate = (
                                            h264_opts.bitrate,
                                            h264_opts.peak_bitrate.unwrap_or(h264_opts.bitrate),
                                        );
                                        match Encoder::new(device.clone(), desc, h264_opts) {
                                            Ok(enc) => enc,
                                            Err(hw_err) => {
                                                crate::diagnostic!(
                                                    "hardware H.264 encoder unavailable ({hw_err}); falling back to software encoder"
                                                );
                                                options.backend = EncoderBackend::Software;
                                                let sw_opts = options_for_size(
                                                    &options,
                                                    VideoCodec::H264,
                                                    size,
                                                    desired_alpha,
                                                    job.video_tier,
                                                    job.rate_scale_pct,
                                                );
                                                Encoder::new(device.clone(), desc, sw_opts)?
                                            }
                                        }
                                    }
                                    Err(hw_err) if options.backend == EncoderBackend::Hardware => {
                                        crate::diagnostic!(
                                            "hardware H.264 encoder unavailable ({hw_err}); falling back to software encoder"
                                        );
                                        options.backend = EncoderBackend::Software;
                                        let fallback = options_for_size(
                                            &options,
                                            VideoCodec::H264,
                                            size,
                                            desired_alpha,
                                            job.video_tier,
                                            job.rate_scale_pct,
                                        );
                                        Encoder::new(device.clone(), desc, fallback)?
                                    }
                                    Err(err) => return Err(err.into()),
                                };
                                crate::diagnostic!(
                                    "video encoder initialized: attachment={} codec={:?} adapter={} backend={} size={}x{} alpha={:?} tier={:?} bitrate={}..={}bps",
                                    job.attachment,
                                    active_codec,
                                    adapter_name(&device),
                                    next.backend_name(),
                                    size[0],
                                    size[1],
                                    desired_alpha,
                                    job.video_tier,
                                    target_bitrate.0,
                                    target_bitrate.1,
                                );
                                current = Some(ActiveEncoder {
                                    attachment: job.attachment,
                                    encoder: next,
                                    last_timestamp: 0,
                                    alpha: desired_alpha,
                                    codec: active_codec,
                                    bitrate: target_bitrate,
                                    lowest_bitrate_since_reconfig: target_bitrate.0,
                                });
                            }
                            let active = current.as_mut().expect("encoder initialized");
                            // NVIDIA H.264 MFT does not expand VBV buffer headroom
                            // via live `set_bitrate`, leaving a promoted window or
                            // post-congestion stream stuck at a shrunken VBV until
                            // a clean reconfigure resets the VBV window.
                            let needs_vbv_reconfig = target_bitrate.0
                                >= active
                                    .lowest_bitrate_since_reconfig
                                    .saturating_mul(3)
                                    / 2;
                            let major_idr_upgrade = needs_vbv_reconfig
                                && (job.keyframe
                                    || (job.video_tier == VideoTier::Active && !job.idle_settle));
                            if active.encoder.description().size != size
                                || active.alpha != desired_alpha
                                || active.codec != active_codec
                                || major_idr_upgrade
                            {
                                let generation = active
                                    .encoder
                                    .description()
                                    .generation
                                    .checked_add(1)
                                    .context("video generation exhausted")?;
                                let reconfigured = options_for_size(
                                    &options,
                                    active_codec,
                                    size,
                                    desired_alpha,
                                    effective_tier,
                                    job.rate_scale_pct,
                                );
                                let reconfig_result = active.encoder.reconfigure(
                                    StreamDescription {
                                        stream_id: job.attachment,
                                        generation,
                                        size,
                                    },
                                    reconfigured,
                                );
                                if let Err(hevc_err) = reconfig_result {
                                    if active_codec == VideoCodec::Hevc {
                                        crate::diagnostic!(
                                            "hardware HEVC reconfigure failed for {}x{} ({hevc_err}); falling back to H.264",
                                            size[0],
                                            size[1]
                                        );
                                        hevc_hardware_failed = true;
                                        active_codec = VideoCodec::H264;
                                        let h264_opts = options_for_size(
                                            &options,
                                            VideoCodec::H264,
                                            size,
                                            desired_alpha,
                                            effective_tier,
                                            job.rate_scale_pct,
                                        );
                                        target_bitrate = (
                                            h264_opts.bitrate,
                                            h264_opts.peak_bitrate.unwrap_or(h264_opts.bitrate),
                                        );
                                        active.encoder.reconfigure(
                                            StreamDescription {
                                                stream_id: job.attachment,
                                                generation,
                                                size,
                                            },
                                            h264_opts,
                                        )?;
                                    } else {
                                        return Err(hevc_err.into());
                                    }
                                }
                                active.alpha = desired_alpha;
                                active.codec = active_codec;
                                active.bitrate = target_bitrate;
                                active.lowest_bitrate_since_reconfig = target_bitrate.0;
                            }
                            let effective_bitrate = if job.idle_settle {
                                // Progressive static refinement only fires when
                                // the wire is completely idle (`sending == 0`).
                                // Grant temporary unthrottled Active CBR
                                // headroom so NVENC immediately drains VBV debt
                                // from low-bitrate/congested scene switches and
                                // refines residual text sharply in ~15-25 KB P-frames;
                                // the next motion frame restores `target_bitrate`.
                                bitrate_for_size_codec_scaled(
                                    size,
                                    VideoTier::Active,
                                    active.codec,
                                    100,
                                )
                            } else {
                                target_bitrate
                            };
                            if active.bitrate != effective_bitrate {
                                // Live focus tier or static-settle bitrate change
                                // updates MFT rate control in place without
                                // tearing down the reference chain or forcing an IDR.
                                let _ = active
                                    .encoder
                                    .set_bitrate(effective_bitrate.0, Some(effective_bitrate.1));
                                active.bitrate = effective_bitrate;
                                active.lowest_bitrate_since_reconfig = active
                                    .lowest_bitrate_since_reconfig
                                    .min(effective_bitrate.0);
                            }
                            if job.keyframe {
                                active.encoder.request_keyframe();
                            }
                            let desired_max_qp = if job.idle_settle {
                                Some(16)
                            } else if job.high_quality_background
                                && matches!(
                                    job.video_tier,
                                    VideoTier::Background | VideoTier::Occluded
                                )
                            {
                                Some(22)
                            } else {
                                None
                            };
                            let _ = active.encoder.set_max_qp(desired_max_qp);
                            let timestamp = job.captured.max(
                                active
                                    .last_timestamp
                                    .checked_add(1)
                                    .context("video time exhausted")?,
                            );
                            if let Some(monitor) = green_input_monitor.as_mut() {
                                monitor.observe(&job.image, job.attachment, job.keyframe);
                            }
                            let packet = active.encoder.encode(
                                &job.image,
                                FrameTiming {
                                    timestamp_100ns: timestamp,
                                    duration_100ns: FRAME_DURATION_100NS,
                                },
                                Wait {
                                    deadline: Instant::now() + Duration::from_secs(3),
                                    cancellation: &job.cancellation,
                                },
                            )?;
                            active.last_timestamp = timestamp;
                            Ok(packet)
                        })();
                        if diagnostics {
                            native::trace("encode_end", Some(job.attachment));
                        }
                        let packet = match notify(job.attachment, false) {
                            Ok(()) => packet,
                            Err(error) => Err(error),
                        };
                        Completion {
                            attachment: job.attachment,
                            packet,
                        }
                    },
                );
                Ok(())
            })?;
        Ok(Self {
            jobs: Some(jobs),
            result,
            ended,
            thread: Some(thread),
        })
    }

    pub fn submit(&self, job: Job) -> Result<bool> {
        match self
            .jobs
            .as_ref()
            .context("encoder worker stopped")?
            .try_send(job)
        {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => anyhow::bail!("encoder worker stopped"),
        }
    }

    pub fn take(&self, attachment: Option<u64>) -> Result<Option<Completion>> {
        ensure!(
            !self.ended.load(Ordering::Acquire),
            "encoder worker terminated unexpectedly"
        );
        Ok(take_completion(&self.result, attachment))
    }

    /// Called only after native input teardown. A synchronous driver call may
    /// outlive its cooperative deadline; shutdown never claims a hard bound.
    pub fn shutdown(&mut self) -> Result<()> {
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("encoder worker panicked"))??;
        }
        Ok(())
    }
}

fn take_completion(
    slot: &Mutex<Option<Completion>>,
    attachment: Option<u64>,
) -> Option<Completion> {
    slot.lock()
        .expect("encoder result poisoned")
        .take()
        .filter(|completion| Some(completion.attachment) == attachment)
}

impl Drop for EncoderWorker {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            crate::diagnostic!("encoder shutdown: {error:#}");
        }
    }
}

// A single result slot cannot block encoder teardown when the actor has retired
// its attachment or stopped consuming. The serial worker preserves job order;
// a newer attachment's completion may replace only an older completion.
fn process_jobs<T, R>(
    receiver: mpsc::Receiver<T>,
    output: Arc<Mutex<Option<R>>>,
    wake: impl Fn(),
    mut encode: impl FnMut(T) -> R,
) {
    while let Ok(job) = receiver.recv() {
        let completed = encode(job);
        *output.lock().expect("encoder result poisoned") = Some(completed);
        wake();
    }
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

fn is_solid_green(bgra: [u8; 4]) -> bool {
    let [b, g, r, _] = bgra;
    g >= 50 && g > r.saturating_add(35) && g > b.saturating_add(35)
}

struct HostGreenSlot {
    staging: ID3D11Texture2D,
    meta: Option<(u64, [u32; 2], bool)>,
}

/// Zero-stall 4-slot ring sampling 5 pixels (20 bytes) from captured BGRA input
/// before encoding via `D3D11_MAP_FLAG_DO_NOT_WAIT` to distinguish source/WGC
/// green frames from downstream codec or presentation artifacts.
struct HostGreenInputMonitor {
    device: Arc<Device>,
    slots: Vec<HostGreenSlot>,
    cursor: usize,
    last_log: Option<Instant>,
}

impl HostGreenInputMonitor {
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
            slots.push(HostGreenSlot {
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

    fn observe(&mut self, image: &Image, attachment: u64, keyframe: bool) {
        let [w, h] = image.size();
        if w < 8 || h < 8 {
            return;
        }
        let idx = self.cursor;
        self.cursor = (self.cursor + 1) % self.slots.len();

        if let Some((old_att, old_size, old_key)) = self.slots[idx].meta.take() {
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
                && samples.iter().all(|&px| is_solid_green(px))
                && self
                    .last_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                self.last_log = Some(Instant::now());
                crate::diagnostic!(
                    "GREEN INPUT DETECTED on host before encode: attachment={} size={}x{} keyframe={} samples={:?}",
                    old_att,
                    old_size[0],
                    old_size[1],
                    old_key,
                    samples,
                );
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
        self.slots[idx].meta = Some((attachment, [w, h], keyframe));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_encoder_has_one_pending_job_and_does_not_block_its_owner() {
        let (jobs, receiver) = mpsc::sync_channel(1);
        let output = Arc::new(Mutex::new(None));
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (wake, woke) = mpsc::channel();
        let result = output.clone();
        let worker = std::thread::spawn(move || {
            process_jobs(
                receiver,
                result,
                || {
                    let _ = wake.send(());
                },
                |job| {
                    if job == 1 {
                        entered.send(()).unwrap();
                        gate.recv().unwrap();
                    }
                    job
                },
            )
        });
        jobs.try_send(1).unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        jobs.try_send(2).unwrap();
        assert!(matches!(jobs.try_send(3), Err(mpsc::TrySendError::Full(3))));
        // The owner remains free to process release/retirement; all communication
        // from it uses try_send and no completion needs to be consumed to stop.
        drop(jobs);
        release.send(()).unwrap();
        woke.recv_timeout(Duration::from_secs(2)).unwrap();
        woke.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert_eq!(output.lock().unwrap().take(), Some(2));
    }

    #[test]
    fn late_retired_completion_cannot_publish_or_fail_the_new_attachment() {
        let slot = Mutex::new(Some(Completion {
            attachment: 10,
            packet: Err(anyhow::anyhow!("retired encode failed")),
        }));
        assert!(take_completion(&slot, Some(11)).is_none());
        *slot.lock().unwrap() = Some(Completion {
            attachment: 11,
            packet: Err(anyhow::anyhow!("current encode failed")),
        });
        assert_eq!(take_completion(&slot, Some(11)).unwrap().attachment, 11);
        assert!(take_completion(&slot, Some(11)).is_none());
    }

    #[test]
    fn bitrate_scales_with_window_area_and_focus_tier_within_bounds() {
        assert_eq!(
            bitrate_for_size([400, 300], VideoTier::Active),
            (ACTIVE_MIN_MEAN_BITRATE, ACTIVE_MIN_PEAK_BITRATE)
        );
        assert_eq!(
            bitrate_for_size([1920, 1080], VideoTier::Active),
            (
                ACTIVE_REFERENCE_MEAN_BITRATE as u32,
                ACTIVE_REFERENCE_PEAK_BITRATE as u32
            )
        );
        let (surface_mean, surface_peak) = bitrate_for_size([2880, 1824], VideoTier::Active);
        assert_eq!(
            (surface_mean, surface_peak),
            (ACTIVE_MAX_MEAN_BITRATE, ACTIVE_MAX_PEAK_BITRATE)
        );
        assert_eq!(
            bitrate_for_size([3840, 2160], VideoTier::Active),
            (ACTIVE_MAX_MEAN_BITRATE, ACTIVE_MAX_PEAK_BITRATE)
        );

        assert_eq!(
            bitrate_for_size([400, 300], VideoTier::Background),
            (BACKGROUND_MIN_MEAN_BITRATE, BACKGROUND_MIN_PEAK_BITRATE)
        );
        assert_eq!(
            bitrate_for_size([1920, 1080], VideoTier::Background),
            (
                BACKGROUND_REFERENCE_MEAN_BITRATE as u32,
                BACKGROUND_REFERENCE_PEAK_BITRATE as u32
            )
        );
        let (bg_mean, bg_peak) = bitrate_for_size([2880, 1824], VideoTier::Background);
        assert_eq!(
            (bg_mean, bg_peak),
            (BACKGROUND_MAX_MEAN_BITRATE, BACKGROUND_MAX_PEAK_BITRATE)
        );
        assert!(bg_mean < surface_mean / 3);

        // Occluded tier keeps completely covered windows at ultra-low preview bitrate.
        let (occ_mean, occ_peak) = bitrate_for_size([2880, 1824], VideoTier::Occluded);
        assert_eq!(
            (occ_mean, occ_peak),
            (OCCLUDED_MAX_MEAN_BITRATE, OCCLUDED_MAX_PEAK_BITRATE)
        );
        assert!(occ_mean <= 500_000 && occ_mean < bg_mean / 5);
        assert_eq!(
            bitrate_for_size([400, 300], VideoTier::Occluded),
            (OCCLUDED_MIN_MEAN_BITRATE, OCCLUDED_MIN_PEAK_BITRATE)
        );

        // Adaptive congestion scaling steps down smoothly while respecting floors.
        let (scaled_mean, scaled_peak) =
            bitrate_for_size_scaled([2880, 1824], VideoTier::Active, 50);
        assert_eq!(scaled_mean, ACTIVE_MAX_MEAN_BITRATE / 2);
        assert_eq!(scaled_peak, ACTIVE_MAX_PEAK_BITRATE / 2);
        let (floor_mean, floor_peak) =
            bitrate_for_size_scaled([400, 300], VideoTier::Active, MIN_RATE_SCALE_PCT);
        assert_eq!(
            (floor_mean, floor_peak),
            (ACTIVE_ADAPTIVE_FLOOR_MEAN, ACTIVE_ADAPTIVE_FLOOR_PEAK)
        );

        // HEVC targets ~70% of H.264 bitrate at equal perceptual quality.
        let (hevc_mean, hevc_peak) =
            bitrate_for_size_codec_scaled([2880, 1824], VideoTier::Active, VideoCodec::Hevc, 100);
        assert_eq!(
            hevc_mean,
            (ACTIVE_MAX_MEAN_BITRATE as u64 * HEVC_BITRATE_PCT / 100) as u32
        );
        assert_eq!(
            hevc_peak,
            (ACTIVE_MAX_PEAK_BITRATE as u64 * HEVC_BITRATE_PCT / 100) as u32
        );
    }
}
