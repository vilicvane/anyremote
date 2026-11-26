//! One decoder on its own MTA. The viewer only submits when the prior result
//! has been consumed. Attachment changes invalidate both queued and running work.
use crate::frame_queue::QueuedFrame;
use anyhow::{Context, Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, DecodedFrame, Decoder, DecoderBackend, DecoderOptions, EncodedFrame,
    Error as VideoError, ErrorKind, FrameTiming, StreamDescription, Wait,
};
use std::{
    io::Write,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{E_NOINTERFACE, E_NOTIMPL},
    Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED,
    Media::MediaFoundation::MF_E_UNSUPPORTED_D3D_TYPE,
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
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
    job: Option<QueuedFrame>,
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
    pub fn new(
        device: Arc<Device>,
        options: DecoderOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 1,
                cancellation: Cancellation::new()?,
                busy: false,
                job: None,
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
                    Self::run(&queue, device, options, &*wake)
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

    fn run(
        shared: &Shared,
        device: Arc<Device>,
        options: DecoderOptions,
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
        let mut decoder = PlaybackDecoder::new(device, options.clone());
        let mut generation = 0;
        loop {
            let state = shared.state.lock().expect("decoder queue poisoned");
            let mut state = shared
                .work
                .wait_while(state, |s| {
                    !s.stopped && s.generation == generation && s.job.is_none()
                })
                .expect("decoder queue poisoned");
            if state.stopped {
                return Ok(());
            }
            let next = state.generation;
            let job = state.job.take();
            let cancellation = state.cancellation.clone();
            drop(state);
            if next != generation {
                // A fresh attachment may reuse the old stream's sequence numbers.
                decoder.codec = None;
                decoder.options.backend = options.backend;
                generation = next;
            }
            let Some(job) = job else {
                continue;
            };
            let result = decode(&mut decoder, job, &cancellation);
            let mut state = shared.state.lock().expect("decoder queue poisoned");
            if state.generation == generation && !state.stopped {
                state.result = Some(result);
                drop(state);
                wake();
            }
        }
    }

    pub fn available(&self) -> bool {
        !self
            .shared
            .state
            .lock()
            .expect("decoder queue poisoned")
            .busy
    }

    pub fn submit(&self, job: QueuedFrame) -> Result<()> {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        ensure!(!state.busy && !state.stopped, "video decoder unavailable");
        state.job = Some(job);
        state.busy = true;
        self.shared.work.notify_one();
        Ok(())
    }

    pub fn take(&self) -> Result<Option<Result<Decoded>>> {
        let mut state = self.shared.state.lock().expect("decoder queue poisoned");
        if let Some(failure) = &state.failure {
            anyhow::bail!("{failure}");
        }
        let result = state.result.take();
        if result.is_some() {
            state.busy = false;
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
        state.job = None;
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
    ) -> Result<DecodedFrame> {
        let decoder = self.codec()?;
        if reset {
            decoder.reset();
        }
        match decoder.decode(packet, wait) {
            Ok(frame) => Ok(frame),
            Err(error) => self.try_software(error, packet, wait),
        }
    }

    fn try_software(
        &mut self,
        error: VideoError,
        packet: &EncodedFrame,
        wait: Wait<'_>,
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
        let _ = writeln!(
            std::io::stderr().lock(),
            "Mapped video uses software H.264 decoding on the same display device: {error}"
        );
        if !packet.is_keyframe() {
            // Recovery requests a fresh IDR before the new reference chain starts.
            return Err(error.into());
        }
        self.codec()?.decode(packet, wait).with_context(|| {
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

fn decode(
    decoder: &mut PlaybackDecoder,
    queued: QueuedFrame,
    cancellation: &Cancellation,
) -> Result<Decoded> {
    let frame = queued.frame;
    let header = frame.header;
    let h264_bytes = frame.h264.len();
    let alpha_bytes = frame.alpha.as_ref().map_or(0, Vec::len);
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
        frame.h264,
        frame.alpha.map_or(AlphaPlane::Opaque, AlphaPlane::Full),
    )?;
    let start = Instant::now();
    let decoded = decoder.decode(
        &packet,
        Wait {
            deadline: start + Duration::from_secs(2),
            cancellation,
        },
        queued.reset_decoder,
    )?;
    Ok(Decoded {
        header,
        image: decoded.into_image(),
        decode_us: start.elapsed().as_micros(),
        h264_bytes,
        alpha_bytes,
    })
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
            if state.job.is_none() {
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
        assert!(decoder.try_software(denied, &idr, wait).is_err());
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
                    }
                )
                .is_err()
        );
        assert_eq!(decoder.options.backend, DecoderBackend::D3d11);

        let decoded = decoder.try_software(unsupported(), &idr, wait)?;
        assert_eq!(decoder.options.backend, DecoderBackend::Software);
        assert!(Arc::ptr_eq(decoded.image().device(), &device));
        for (actual, expected) in decoded.image().readback()?[..4]
            .iter()
            .zip([32, 64, 96, 255])
        {
            assert!(actual.abs_diff(expected) <= 6);
        }
        // A native error on an already software decoder cannot trigger another fallback.
        assert!(decoder.try_software(unsupported(), &idr, wait).is_err());
        assert_eq!(
            decoder.decode(&delta, wait, false)?.sequence(),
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
                .try_software(unsupported(), &delta, wait)
                .is_err()
        );
        assert!(interrupted.codec.is_none());
        assert_eq!(
            interrupted.decode(&idr, wait, true)?.sequence(),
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
        let pixels = decoded.image.readback()?;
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
}
