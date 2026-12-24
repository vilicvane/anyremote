//! One bounded encoder thread. Native window/input ownership never crosses it.
use crate::native;
use anyhow::{Context, Result, ensure};
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaMode, Cancellation, EncodedFrame, Encoder, EncoderBackend, EncoderOptions, FrameTiming,
    StreamDescription, Wait,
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

const FRAME_RATE: [u32; 2] = [60, 1];
const FRAME_DURATION_100NS: i64 = 166_667;
const GOP_FRAMES: u32 = 600;
const REFERENCE_PIXELS: u64 = 1920 * 1080;
const REFERENCE_MEAN_BITRATE: u64 = 16_000_000;
const REFERENCE_PEAK_BITRATE: u64 = 28_000_000;
const MIN_MEAN_BITRATE: u32 = 6_000_000;
const MAX_MEAN_BITRATE: u32 = 48_000_000;
const MIN_PEAK_BITRATE: u32 = 12_000_000;
const MAX_PEAK_BITRATE: u32 = 64_000_000;

fn bitrate_for_size(size: [u32; 2]) -> (u32, u32) {
    let pixels = u64::from(size[0]).saturating_mul(u64::from(size[1]));
    let mean = pixels
        .saturating_mul(REFERENCE_MEAN_BITRATE)
        .div_ceil(REFERENCE_PIXELS)
        .clamp(u64::from(MIN_MEAN_BITRATE), u64::from(MAX_MEAN_BITRATE)) as u32;
    let peak = pixels
        .saturating_mul(REFERENCE_PEAK_BITRATE)
        .div_ceil(REFERENCE_PIXELS)
        .clamp(u64::from(MIN_PEAK_BITRATE), u64::from(MAX_PEAK_BITRATE))
        .max(u64::from(mean)) as u32;
    (mean, peak)
}

fn options_for_size(base: &EncoderOptions, size: [u32; 2], alpha: AlphaMode) -> EncoderOptions {
    let (bitrate, peak) = bitrate_for_size(size);
    EncoderOptions {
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
    pub preserve_alpha: bool,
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
                let _wake = WakeOnExit(thread_id, wake, worker_ended);
                let _apartment = native::Apartment::new()?;
                let mut current: Option<(u64, Encoder, i64, AlphaMode)> = None;
                let mut options = EncoderOptions {
                    backend: if software {
                        EncoderBackend::Software
                    } else {
                        EncoderBackend::Hardware
                    },
                    frame_rate: FRAME_RATE,
                    bitrate: MIN_MEAN_BITRATE,
                    peak_bitrate: Some(MIN_PEAK_BITRATE),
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
                            let sized_options = options_for_size(&options, size, desired_alpha);
                            if current
                                .as_ref()
                                .is_none_or(|(id, _, _, _)| *id != job.attachment)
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
                                    Err(hw_err) if options.backend == EncoderBackend::Hardware => {
                                        crate::diagnostic!(
                                            "hardware H.264 encoder unavailable ({hw_err}); falling back to software encoder"
                                        );
                                        options.backend = EncoderBackend::Software;
                                        let fallback =
                                            options_for_size(&options, size, desired_alpha);
                                        Encoder::new(device.clone(), desc, fallback)?
                                    }
                                    Err(err) => return Err(err.into()),
                                };
                                crate::diagnostic!(
                                    "H.264 encoder initialized: attachment={} backend={} size={}x{} alpha={:?} bitrate={}..={}bps",
                                    job.attachment,
                                    next.backend_name(),
                                    size[0],
                                    size[1],
                                    desired_alpha,
                                    sized_options.bitrate,
                                    sized_options.peak_bitrate.unwrap_or(sized_options.bitrate),
                                );
                                current = Some((job.attachment, next, 0, desired_alpha));
                            }
                            let (_, encoder, last_time, current_alpha) =
                                current.as_mut().expect("encoder initialized");
                            if encoder.description().size != size || *current_alpha != desired_alpha
                            {
                                let generation = encoder
                                    .description()
                                    .generation
                                    .checked_add(1)
                                    .context("video generation exhausted")?;
                                let reconfigured = options_for_size(&options, size, desired_alpha);
                                encoder.reconfigure(
                                    StreamDescription {
                                        stream_id: job.attachment,
                                        generation,
                                        size,
                                    },
                                    reconfigured,
                                )?;
                                *current_alpha = desired_alpha;
                            }
                            if job.keyframe {
                                encoder.request_keyframe();
                            }
                            let timestamp = job
                                .captured
                                .max(last_time.checked_add(1).context("video time exhausted")?);
                            let packet = encoder.encode(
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
                            *last_time = timestamp;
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
    fn bitrate_scales_with_window_area_within_bounds() {
        assert_eq!(
            bitrate_for_size([400, 300]),
            (MIN_MEAN_BITRATE, MIN_PEAK_BITRATE)
        );
        assert_eq!(
            bitrate_for_size([1920, 1080]),
            (REFERENCE_MEAN_BITRATE as u32, REFERENCE_PEAK_BITRATE as u32)
        );
        let (surface_mean, surface_peak) = bitrate_for_size([2880, 1824]);
        assert!((36_000_000..=MAX_MEAN_BITRATE).contains(&surface_mean));
        assert!(surface_peak >= surface_mean && surface_peak <= MAX_PEAK_BITRATE);
        assert_eq!(
            bitrate_for_size([3840, 2160]),
            (MAX_MEAN_BITRATE, MAX_PEAK_BITRATE)
        );
    }
}
