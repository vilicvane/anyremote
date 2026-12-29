use crate::{Cancellation, codec};
use anyremote_windows_graphics::Image;
use std::{fmt, time::Instant};

/// Stable category of a video failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Invalid dimensions, limits, metadata or pixel format.
    InvalidArgument,
    /// The operation was cancelled.
    Cancelled,
    /// The operation's deadline elapsed.
    Deadline,
    /// Recreate or reconfigure the encoder, or reset the decoder.
    ResetRequired,
    /// The frame belongs to an old generation, sequence or timestamp.
    StaleFrame,
    /// A complete IDR frame is required to establish a reference chain.
    MissingKeyframe,
    /// The D3D device was removed or reset; replace the shared device.
    DeviceLost,
    /// A native codec or graphics operation failed.
    Platform,
}

/// A classified failure retaining its original diagnostic chain.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    source: anyhow::Error,
}
impl Error {
    pub(crate) fn message(kind: ErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            source: anyhow::anyhow!(message),
        }
    }
    pub(crate) fn invalid(message: &'static str) -> Self {
        Self::message(ErrorKind::InvalidArgument, message)
    }
    /// Stable error category.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
    /// Original Windows HRESULT, including failures wrapped by graphics.
    pub fn hresult(&self) -> Option<i32> {
        for cause in self.source.chain() {
            if let Some(error) = cause.downcast_ref::<windows_core::Error>() {
                return Some(error.code().0);
            }
            if let Some(error) = cause.downcast_ref::<anyremote_windows_graphics::Error>()
                && let Some(code) = error.hresult()
            {
                return Some(code);
            }
        }
        None
    }
}
impl From<anyhow::Error> for Error {
    fn from(source: anyhow::Error) -> Self {
        let mut kind = match source.downcast_ref::<codec::Failure>() {
            Some(codec::Failure::Cancelled) => ErrorKind::Cancelled,
            Some(codec::Failure::Deadline) => ErrorKind::Deadline,
            Some(codec::Failure::Poisoned) => ErrorKind::ResetRequired,
            _ => ErrorKind::Platform,
        };
        for cause in source.chain() {
            if let Some(error) = cause.downcast_ref::<anyremote_windows_graphics::Error>()
                && error.kind() == anyremote_windows_graphics::ErrorKind::DeviceLost
            {
                kind = ErrorKind::DeviceLost;
            }
            if let Some(error) = cause.downcast_ref::<windows_core::Error>()
                && matches!(
                    error.code().0 as u32,
                    0x887A0005 | 0x887A0006 | 0x887A0007 | 0x887A0020
                )
            {
                kind = ErrorKind::DeviceLost;
            }
        }
        Self { kind, source }
    }
}
impl From<anyremote_windows_graphics::Error> for Error {
    fn from(value: anyremote_windows_graphics::Error) -> Self {
        Self::from(anyhow::Error::new(value))
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.source)
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}
/// Result of a video operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Application-assigned identity and visible dimensions of one reference chain.
///
/// A stream ID must identify one logical producer. A generation must increase
/// when its encoder is replaced or reconfigured, including device recovery.
/// Window identity and capture/layout revisions remain application state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamDescription {
    /// Nonzero logical stream identity.
    pub stream_id: u64,
    /// Nonzero, strictly increasing encoder generation within a stream.
    pub generation: u64,
    /// Visible BGRA width and height, which may be odd.
    pub size: [u32; 2],
}
impl StreamDescription {
    /// Padded H.264 extent. Padding repeats the last visible edge and is cropped
    /// after decoding. Native negotiation can reject otherwise valid sizes.
    pub fn coded_size(&self) -> Result<[u32; 2]> {
        if self.stream_id == 0
            || self.generation == 0
            || self.size.iter().any(|&n| n == 0 || n > 16384)
        {
            return Err(Error::invalid(
                "nonzero identity and dimensions in 1..=16384 are required",
            ));
        }
        Ok(self.size.map(|n| ((n + 15) & !15).max(48)))
    }
}

/// Presentation timing in Media Foundation's 100 ns units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTiming {
    /// Nonnegative and strictly increasing within a generation; no wall-clock interpretation.
    pub timestamp_100ns: i64,
    /// Positive frame duration. No frame is held to wait for this duration.
    pub duration_100ns: i64,
}
impl FrameTiming {
    pub(crate) fn validate(self) -> Result<()> {
        if self.timestamp_100ns < 0
            || self.duration_100ns <= 0
            || self
                .timestamp_100ns
                .checked_add(self.duration_100ns)
                .is_none()
        {
            return Err(Error::invalid(
                "timestamp must be nonnegative, duration positive, and their sum must fit i64",
            ));
        }
        Ok(())
    }
}

/// An explicit deadline and cancellation signal for one operation.
///
/// Asynchronous MFT waits wake immediately on cancellation. Synchronous COM/GPU
/// calls cannot be interrupted: cancellation/deadline is checked at boundaries.
/// This does not impose a hard upper bound on a blocked driver call.
#[derive(Clone, Copy)]
pub struct Wait<'a> {
    /// Absolute deadline for this operation, including event waits.
    pub deadline: Instant,
    /// Cloneable manual-reset cancellation signal; use a fresh signal to retry.
    pub cancellation: &'a Cancellation,
}
impl<'a> Wait<'a> {
    pub(crate) fn native(self) -> codec::Wait<'a> {
        codec::Wait {
            deadline: self.deadline,
            cancellation: self.cancellation,
        }
    }
    pub(crate) fn check(self) -> Result<()> {
        self.native().check().map_err(Error::from)
    }
}

/// Video bitstream codec used by an [`Encoder`](crate::Encoder), [`Decoder`](crate::Decoder), and [`EncodedFrame`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// ITU-T H.264 / AVC Annex B.
    #[default]
    H264,
    /// ITU-T H.265 / HEVC Annex B (8-bit 4:2:0 Main profile).
    Hevc,
}

/// Strict encoder selection. Initialization never silently switches backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderBackend {
    /// Enumerate a hardware H.264 MFT using shared D3D11 surfaces.
    Hardware,
    /// Use the Microsoft software encoder with explicit CPU NV12 transfer.
    Software,
}
/// Decoder surface mode, not an assertion about the driver's internal execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderBackend {
    /// Request D3D11 acceleration and owned GPU output. Windows may internally
    /// decode in software; this mode alone is not proof of hardware decoding.
    D3d11,
    /// Explicit CPU decoding followed by upload to the shared device.
    Software,
}
/// Treatment of premultiplied BGRA input alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaMode {
    /// Preserve alpha losslessly in a separate plane; encode straight RGB.
    Preserve,
    /// Discard alpha and encode the input RGB channels as opaque pixels.
    Opaque,
}

/// Encoder configuration. Allocation limits cover individual images and packets,
/// not the total memory reserved internally by Windows or a driver.
#[derive(Clone, Debug)]
pub struct EncoderOptions {
    /// Required encoder implementation.
    pub backend: EncoderBackend,
    /// Video bitstream codec to encode.
    pub codec: VideoCodec,
    /// Target bits per second in CBR or Peak-Constrained VBR mode (when `qp` is absent).
    pub bitrate: u32,
    /// Optional peak bits per second (`>= bitrate`). When set and `qp` is absent,
    /// the encoder requests Peak-Constrained VBR (falling back to CBR if the MFT
    /// declines) so desktop IDRs and rapid scrolls stay sharp without fixed-CBR
    /// quantization spikes.
    pub peak_bitrate: Option<u32>,
    /// Nominal frame rate numerator/denominator, independent of actual timestamps.
    pub frame_rate: [u32; 2],
    /// Optional H.264 quality quantizer, in 0..=51. A selected native encoder
    /// may support a narrower range and rejects unsupported values explicitly.
    pub qp: Option<u8>,
    /// Maximum distance between keyframes; must be positive.
    pub gop_frames: u32,
    /// Maximum bytes in an uncompressed padded BGRA frame or native sample.
    pub max_frame_bytes: usize,
    /// Maximum combined H.264 and alpha payload per encoded frame.
    pub max_packet_bytes: usize,
    /// Alpha handling policy.
    pub alpha: AlphaMode,
}
impl Default for EncoderOptions {
    fn default() -> Self {
        Self {
            backend: EncoderBackend::Hardware,
            codec: VideoCodec::H264,
            bitrate: 8_000_000,
            peak_bitrate: None,
            frame_rate: [60, 1],
            qp: None,
            gop_frames: 120,
            max_frame_bytes: 256 * 1024 * 1024,
            max_packet_bytes: 32 * 1024 * 1024,
            alpha: AlphaMode::Preserve,
        }
    }
}
/// Decoder configuration. No packet queue or implicit backend fallback is used.
#[derive(Clone, Debug)]
pub struct DecoderOptions {
    /// Requested decoding surface mode.
    pub backend: DecoderBackend,
    /// Expected video bitstream codec.
    pub codec: VideoCodec,
    /// Maximum uncompressed padded BGRA/native sample bytes.
    pub max_frame_bytes: usize,
    /// Maximum combined H.264/HEVC and alpha bytes accepted per packet.
    pub max_packet_bytes: usize,
}
impl Default for DecoderOptions {
    fn default() -> Self {
        Self {
            backend: DecoderBackend::D3d11,
            codec: VideoCodec::H264,
            max_frame_bytes: 256 * 1024 * 1024,
            max_packet_bytes: 32 * 1024 * 1024,
        }
    }
}

/// Lossless alpha alongside lossy H.264 color; this defines no wire encoding.
///
/// Opaque detection runs on the GPU. Nonopaque frames currently carry a complete,
/// uncompressed, tightly packed alpha plane, including when transparency is sparse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlphaPlane {
    /// All visible pixels have alpha 255 and require no payload.
    Opaque,
    /// One alpha byte per visible pixel in row order.
    Full(Vec<u8>),
}
impl AlphaPlane {
    /// Number of payload bytes.
    pub fn len(&self) -> usize {
        match self {
            Self::Opaque => 0,
            Self::Full(bytes) => bytes.len(),
        }
    }
    /// Whether no alpha payload is needed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn validate(&self, size: [u32; 2]) -> Result<()> {
        if let Self::Full(bytes) = self
            && bytes.len() as u64 != u64::from(size[0]) * u64::from(size[1])
        {
            return Err(Error::invalid(
                "alpha plane does not match visible dimensions",
            ));
        }
        Ok(())
    }
}

/// One independently owned Annex B video access unit and its alpha/timing metadata.
/// Transport must preserve every field and the frame boundary as one unit.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    description: StreamDescription,
    codec: VideoCodec,
    sequence: u64,
    timing: FrameTiming,
    frame_rate: [u32; 2],
    data: Vec<u8>,
    alpha: AlphaPlane,
    keyframe: bool,
}
impl EncodedFrame {
    /// Reconstruct an H.264 packet from an application-owned transport. Metadata
    /// and elementary Annex B framing are validated; decoding validates the bitstream.
    /// Apply transport allocation limits before allocating these vectors.
    pub fn from_parts(
        description: StreamDescription,
        sequence: u64,
        timing: FrameTiming,
        frame_rate: [u32; 2],
        data: Vec<u8>,
        alpha: AlphaPlane,
    ) -> Result<Self> {
        Self::from_parts_with_codec(
            description,
            VideoCodec::H264,
            sequence,
            timing,
            frame_rate,
            data,
            alpha,
        )
    }
    /// Reconstruct a packet with an explicit [`VideoCodec`] from an application-owned
    /// transport, validating Annex B picture and recovery-parameter NAL framing.
    pub fn from_parts_with_codec(
        description: StreamDescription,
        codec: VideoCodec,
        sequence: u64,
        timing: FrameTiming,
        frame_rate: [u32; 2],
        data: Vec<u8>,
        alpha: AlphaPlane,
    ) -> Result<Self> {
        description.coded_size()?;
        timing.validate()?;
        if sequence == 0 || frame_rate.contains(&0) {
            return Err(Error::invalid("sequence and frame rate must be nonzero"));
        }
        alpha.validate(description.size)?;
        let summary = codec::scan_nals(codec, &data)
            .map_err(|_| Error::invalid("packet has malformed Annex B NAL headers"))?;
        if !summary.has_picture {
            return Err(Error::invalid("packet must contain an Annex B picture"));
        }
        if summary.is_keyframe && !summary.has_recovery_headers {
            return Err(Error::invalid(
                "keyframe packets must include sequence parameter headers for independent recovery",
            ));
        }
        Ok(Self {
            description,
            codec,
            sequence,
            timing,
            frame_rate,
            data,
            alpha,
            keyframe: summary.is_keyframe,
        })
    }
    /// Construct an encoded frame whose bitstream NAL structure was already
    /// verified by the local encoder. Still validates metadata and alpha size.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_validated_parts(
        description: StreamDescription,
        codec: VideoCodec,
        sequence: u64,
        timing: FrameTiming,
        frame_rate: [u32; 2],
        data: Vec<u8>,
        alpha: AlphaPlane,
        keyframe: bool,
    ) -> Result<Self> {
        description.coded_size()?;
        timing.validate()?;
        if sequence == 0 || frame_rate.contains(&0) {
            return Err(Error::invalid("sequence and frame rate must be nonzero"));
        }
        alpha.validate(description.size)?;
        Ok(Self {
            description,
            codec,
            sequence,
            timing,
            frame_rate,
            data,
            alpha,
            keyframe,
        })
    }
    /// Application-assigned stream identity, generation and visible extent.
    pub fn description(&self) -> StreamDescription {
        self.description
    }
    /// Bitstream codec of this access unit.
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }
    /// Monotonically increasing, nonzero sequence within this generation.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Presentation timestamp and duration associated with exactly this picture.
    pub fn timing(&self) -> FrameTiming {
        self.timing
    }
    /// Nominal rate used to configure the encoder.
    pub fn frame_rate(&self) -> [u32; 2] {
        self.frame_rate
    }
    /// Whether the access unit contains IDR, SPS and PPS NAL units.
    pub fn is_keyframe(&self) -> bool {
        self.keyframe
    }
    /// H.264 Annex B access unit bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// Lossless visible alpha plane.
    pub fn alpha(&self) -> &AlphaPlane {
        &self.alpha
    }
    /// Move ownership of the compressed bitstream and alpha plane without copying.
    pub fn into_parts(self) -> (Vec<u8>, AlphaPlane) {
        (self.data, self.alpha)
    }
    /// Combined compressed color and uncompressed alpha payload length.
    pub fn payload_len(&self) -> usize {
        self.data.len().saturating_add(self.alpha.len())
    }
}

/// Owned premultiplied BGRA picture, detached from the decoder's sample pool.
pub struct DecodedFrame {
    pub(crate) image: Image,
    pub(crate) description: StreamDescription,
    pub(crate) sequence: u64,
    pub(crate) timing: FrameTiming,
}
impl DecodedFrame {
    /// Owned GPU image; holding it never pins a Media Foundation sample.
    pub fn image(&self) -> &Image {
        &self.image
    }
    /// Take ownership of the image.
    pub fn into_image(self) -> Image {
        self.image
    }
    /// Original stream metadata.
    pub fn description(&self) -> StreamDescription {
        self.description
    }
    /// Original packet sequence.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Original presentation timing.
    pub fn timing(&self) -> FrameTiming {
        self.timing
    }
}

pub(crate) fn validate_limits(
    description: StreamDescription,
    rate: [u32; 2],
    frame: usize,
    packet: usize,
) -> Result<()> {
    let size = description.coded_size()?;
    if rate.contains(&0)
        || packet == 0
        || packet > frame
        || frame > u32::MAX as usize
        || u64::from(size[0]) * u64::from(size[1]) * 4 > frame as u64
    {
        return Err(Error::invalid(
            "dimensions, rate or allocation limits are invalid",
        ));
    }
    Ok(())
}
