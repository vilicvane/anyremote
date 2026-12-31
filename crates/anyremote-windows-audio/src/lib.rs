//! Event-driven WASAPI capture without a transport, codec or worker runtime.
//!
//! Captures are opened on their consuming thread and own an MTA reference.
//! [`Capture::run`] blocks on Windows events and calls the consumer synchronously.
//! Samples are interleaved signed 16-bit little-endian PCM, 48 kHz, stereo.
//! WASAPI performs format conversion at the endpoint boundary. System microphone
//! processing is enabled by default; no additional DSP is applied by this crate.
//!
//! Callers must obtain consent before opening a microphone and promptly consume
//! packets. No application FIFO is introduced, but blocking the callback can
//! still overrun the operating system's audio buffer.
#![cfg(windows)]
#![doc = include_str!("../README.md")]

mod backend;
pub use backend::AudioThreadBoost;
use std::{fmt, marker::PhantomData, num::NonZeroU32, ops::ControlFlow, rc::Rc, sync::Arc};
use windows::Win32::System::{
    Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    Threading::SetEvent,
};

/// Metadata for an active Windows microphone capture endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrophoneDevice {
    /// Stable Windows MMDevice endpoint identifier (usable with [`Source::Microphone`]).
    pub id: String,
    /// Human-readable device friendly name shown in Windows Sound settings.
    pub name: String,
    /// True when this endpoint is the current Windows default microphone.
    pub is_default: bool,
}

/// Enumerate active Windows microphone capture endpoints (`eCapture`, `DEVICE_STATE_ACTIVE`).
///
/// Safe to call from either MTA or already-initialized STA threads. Returns an
/// empty list when no active capture device is present.
pub fn list_microphones() -> Result<Vec<MicrophoneDevice>, Error> {
    backend::list_microphones().map_err(Error::from)
}

/// Output samples per second.
pub const SAMPLE_RATE: u32 = 48_000;
/// Interleaved channels in every packet.
pub const CHANNELS: u16 = 2;

/// Explicit capture source.
#[derive(Debug, Clone)]
pub enum Source {
    /// Audio rendered by this process and its descendants, isolated from other apps.
    ProcessTree(NonZeroU32),
    /// Audio rendered by all applications in the current Windows session,
    /// excluding the caller's own process tree.
    SessionLoopback,
    /// Current default capture endpoint (`eCommunications` for
    /// [`Processing::Communications`], `eConsole` otherwise); changes stop the run.
    DefaultMicrophone,
    /// An explicit MMDevice capture endpoint ID.
    Microphone(String),
}
/// Requested microphone processing. Effects depend on the device and Windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Processing {
    /// Communications category, retaining available platform voice processing.
    #[default]
    Communications,
    /// Ordinary system processing in the Other audio category.
    System,
    /// Request RAW; only RAW_MODE_UNSUPPORTED permits fallback to System.
    /// The actual result is reported by `Capture::endpoint_info`.
    PreferRaw,
}
/// Why an event-driven capture loop stopped normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The caller signaled cancellation, including before entering `run`.
    Cancelled,
    /// The specific process handle exited; a reused PID is never followed.
    ProcessExited,
    /// The selected endpoint disappeared or the default microphone changed.
    /// Reopen explicitly to choose a new device.
    DeviceChanged,
    /// The consumer returned `ControlFlow::Break(())`.
    ConsumerStopped,
}
/// Native failure with its full source chain and optional Windows HRESULT.
#[derive(Debug)]
pub struct Error(anyhow::Error);
impl Error {
    /// Original Windows error code, when present in the source chain.
    pub fn hresult(&self) -> Option<i32> {
        self.0
            .chain()
            .find_map(|e| e.downcast_ref::<windows::core::Error>().map(|e| e.code().0))
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}
impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self(e)
    }
}

/// Cloneable manual-reset cancellation, safe to signal from another thread.
/// It remains signaled permanently; create a new token for a new run.
#[derive(Clone)]
pub struct Cancellation(Arc<backend::Event>);
impl Cancellation {
    /// Allocate an unsignaled Windows event.
    pub fn new() -> Result<Self, Error> {
        Ok(Self(Arc::new(backend::Event::manual()?)))
    }
    /// Interrupt a wait. An active consumer callback must return before stopping.
    pub fn cancel(&self) -> Result<(), Error> {
        // SAFETY: the Arc keeps this owned event handle alive through SetEvent.
        unsafe { SetEvent(self.0.handle()) }.map_err(|e| Error(e.into()))
    }
}

/// Owned audio samples and the original WASAPI timing metadata.
#[derive(Debug)]
pub struct Packet {
    /// Interleaved signed i16 LE PCM; silent packets contain actual zero bytes.
    pub pcm: Vec<u8>,
    /// Number of stereo frames, not the number of individual channel samples.
    pub frames: u32,
    /// Device position in frames.
    pub device_position: u64,
    /// QPC-derived 100 ns timestamp. Check `timestamp_valid` before using it.
    pub qpc_100ns: u64,
    /// True when WASAPI marked the timestamp trustworthy.
    pub timestamp_valid: bool,
    /// A discontinuity was reported; downstream codecs may need a new timeline.
    pub discontinuity: bool,
    /// WASAPI marked the packet silent.
    pub silent: bool,
}

/// Snapshot of endpoint conversion and processing policy at open time.
#[derive(Debug, Clone)]
pub struct EndpointInfo {
    /// Requested policy, with RAW fallback reflected separately.
    pub processing: Processing,
    /// True only if the endpoint accepted the RAW request; not proof of no hardware DSP.
    pub raw_accepted: bool,
    /// Why a RAW request fell back to ordinary system processing.
    pub fallback_reason: Option<String>,
    /// Device engine sample rate before WASAPI conversion.
    pub mix_sample_rate: u32,
    /// Device engine channel count before WASAPI conversion.
    pub mix_channels: u16,
    /// Size of the initialized shared buffer in output frames.
    pub buffer_frames: u32,
    /// Stream latency reported by WASAPI, in 100 ns units.
    pub stream_latency_100ns: i64,
}

struct Apartment(PhantomData<Rc<()>>);
impl Apartment {
    fn new() -> Result<Self, Error> {
        // SAFETY: paired with CoUninitialize on the same !Send owner; existing STA fails.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| Error(e.into()))?;
        Ok(Self(PhantomData))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: one reference was acquired on this same thread, even for S_FALSE.
        unsafe { CoUninitialize() };
    }
}

/// Thread-bound active capture. Drop stops WASAPI before releasing the MTA.
pub struct Capture {
    inner: backend::Capture,
    _apartment: Apartment,
}
impl Capture {
    /// Open and start capture on the current thread. Process loopback ignores
    /// `processing`; it captures the app's rendered samples, not microphone input.
    /// Process activation waits for its native completion event with a 10-second
    /// failure deadline. This timeout is not an audio sampling or pacing timer.
    pub fn open(source: Source, processing: Processing) -> Result<Self, Error> {
        let apartment = Apartment::new()?;
        let policy = match processing {
            Processing::Communications => backend::Processing::Communications,
            Processing::System => backend::Processing::System,
            Processing::PreferRaw => backend::Processing::Raw,
        };
        let inner = match source {
            Source::ProcessTree(pid) => backend::Capture::start(pid.get())?,
            Source::SessionLoopback => backend::Capture::start_session_loopback()?,
            Source::DefaultMicrophone => backend::Capture::capture_device(None, policy)?,
            Source::Microphone(id) => backend::Capture::capture_device(Some(&id), policy)?,
        };
        Ok(Self {
            inner,
            _apartment: apartment,
        })
    }
    /// Endpoint details for microphones. Process loopback is endpoint-independent.
    pub fn endpoint_info(&self) -> Option<EndpointInfo> {
        self.inner.endpoint_info.as_ref().map(|i| EndpointInfo {
            processing: match i.processing {
                backend::Processing::Communications => Processing::Communications,
                backend::Processing::System => Processing::System,
                backend::Processing::Raw => Processing::PreferRaw,
            },
            raw_accepted: i.raw_accepted,
            fallback_reason: i.fallback_reason.clone(),
            mix_sample_rate: i.mix_format.rate,
            mix_channels: i.mix_format.channels,
            buffer_frames: i.buffer_frames,
            stream_latency_100ns: i.stream_latency_100ns,
        })
    }
    /// Consume packets as WASAPI signals readiness; no periodic wakeup. Cancel
    /// wins over readiness. Returning does not close the capture; Drop does.
    pub fn run(
        &mut self,
        cancel: &Cancellation,
        mut consume: impl FnMut(Packet) -> ControlFlow<()>,
    ) -> Result<StopReason, Error> {
        self.inner
            .run_until(cancel.0.handle(), |p| {
                Ok(consume(Packet {
                    pcm: p.pcm,
                    frames: p.frames,
                    device_position: p.device_position,
                    qpc_100ns: p.qpc_100ns,
                    timestamp_valid: p.flags & 4 == 0,
                    discontinuity: p.flags & 1 != 0,
                    silent: p.flags & 2 != 0,
                })
                .is_continue())
            })
            .map_err(Error::from)
    }

    /// Consume packets like [`Self::run`], reusing one internal PCM buffer
    /// across callbacks to avoid per-packet heap allocations (and repeated
    /// zero-fills across consecutive silent packets) on continuous capture loops.
    pub fn run_reusing(
        &mut self,
        cancel: &Cancellation,
        mut consume: impl FnMut(&Packet) -> ControlFlow<()>,
    ) -> Result<StopReason, Error> {
        self.inner
            .run_until_reusing(
                cancel.0.handle(),
                |packet| Ok(consume(packet).is_continue()),
            )
            .map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_is_cloneable_and_stays_signaled() {
        use windows::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
        let token = Cancellation::new().unwrap();
        let other = token.clone();
        std::thread::spawn(move || other.cancel().unwrap())
            .join()
            .unwrap();
        // SAFETY: token owns a valid live event; zero timeout is a state query.
        assert_eq!(
            // SAFETY: token owns a live event; this zero-time wait only queries its state.
            unsafe { WaitForSingleObject(token.0.handle(), 0) },
            WAIT_OBJECT_0
        );
        token.cancel().unwrap();
    }
}
