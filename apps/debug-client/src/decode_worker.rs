//! One decoder on its own MTA. The viewer only submits when the prior result
//! has been consumed. Attachment changes invalidate both queued and running work.
use crate::frame_queue::QueuedFrame;
use anyhow::{Result, ensure};
use anyremote_session::media::VideoHeader;
use anyremote_windows_graphics::{Device, Image};
use anyremote_windows_video::{
    AlphaPlane, Cancellation, Decoder, DecoderOptions, EncodedFrame, FrameTiming,
    StreamDescription, Wait,
};
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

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
        let mut decoder = None;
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
                decoder = None;
                generation = next;
            }
            let Some(job) = job else {
                continue;
            };
            let result = (|| {
                if decoder.is_none() {
                    decoder = Some(Decoder::new(device.clone(), options.clone())?);
                }
                decode(
                    decoder.as_mut().expect("decoder initialized"),
                    job,
                    &cancellation,
                )
            })();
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

fn decode(
    decoder: &mut Decoder,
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
    if queued.reset_decoder {
        decoder.reset();
    }
    let start = Instant::now();
    let decoded = decoder.decode(
        &packet,
        Wait {
            deadline: start + Duration::from_secs(2),
            cancellation,
        },
    )?;
    Ok(Decoded {
        header,
        image: decoded.image().clone(),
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

    #[test]
    fn sta_submits_without_waiting_and_never_receives_the_retired_image() -> Result<()> {
        let device = Device::new(DevicePolicy::Warp)?;
        let source = device.clone();
        let packet = thread::spawn(move || -> Result<_> {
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
            Ok(encoder.encode(
                &image,
                FrameTiming {
                    timestamp_100ns: 0,
                    duration_100ns: 166667,
                },
                Wait {
                    deadline: Instant::now() + Duration::from_secs(5),
                    cancellation: &Cancellation::new()?,
                },
            )?)
        })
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
