//! Bounded video framing with lossless alpha compression. No native GPU API.

use crate::protocol::{Geometry, ViewTarget};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum wire payload and uncompressed H.264 plus alpha bytes in one frame.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Maximum uncompressed visible BGRA bytes represented by one frame.
pub const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;
/// Bounded number of native surfaces represented by one composed picture.
pub const MAX_SURFACES: usize = 16;
/// Maximum concurrent pipelined video frames a host may keep in flight for a
/// single focused attachment. Host IPC/transport queue bounds and client
/// out-of-order reorder tolerances derive from this constant.
pub const MAX_ACTIVE_VIDEO_IN_FLIGHT: u8 = 5;
const MAX_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const MAGIC: [u8; 4] = *b"ARV1";
/// Persistent per-attachment bidirectional QUIC video stream magic.
pub const STREAM_MAGIC: [u8; 4] = *b"ARV2";

/// Video bitstream codec carried inside a [`VideoFrame`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
}

impl VideoCodec {
    pub fn is_h264(&self) -> bool {
        matches!(self, Self::H264)
    }
}

/// One captured surface in the composed picture's top-to-bottom input order.
/// Window/client rectangles retain their native physical screen geometry;
/// every capture origin is the same composed canvas origin.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SurfaceMapping {
    pub window_id: u64,
    pub geometry: Geometry,
    pub enabled: bool,
    pub foreground: bool,
    /// Time of these surface pixels, even when another surface changes later.
    pub capture_timestamp_100ns: i64,
}

/// Check routing metadata independently of a media payload.
pub fn validate_surfaces(surfaces: &[SurfaceMapping], origin: [i32; 2]) -> Result<()> {
    ensure!(
        !surfaces.is_empty() && surfaces.len() <= MAX_SURFACES,
        "invalid composed surface count"
    );
    for (index, surface) in surfaces.iter().enumerate() {
        ensure!(
            surface.window_id != 0
                && !surfaces[..index]
                    .iter()
                    .any(|old| old.window_id == surface.window_id),
            "zero or duplicate surface identity"
        );
        ensure!(
            surface.geometry.capture_origin == origin,
            "surface canvas origin differs"
        );
        ensure!(
            surface.capture_timestamp_100ns >= 0,
            "invalid surface capture time"
        );
        for rect in [surface.geometry.window, surface.geometry.client] {
            ensure!(
                rect[2] > rect[0] && rect[3] > rect[1],
                "empty or inverted surface geometry"
            );
        }
    }
    Ok(())
}

/// The geometry and input scope belonging to exactly one captured picture.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub enum ViewMapping {
    Window {
        window_id: u64,
        geometry: Geometry,
        surfaces: Vec<SurfaceMapping>,
    },
    Desktop {
        display_id: u64,
        revision: u64,
        bounds: [i32; 4],
        dpi: u32,
    },
}

impl ViewMapping {
    pub fn origin(&self) -> [i32; 2] {
        match self {
            Self::Window { geometry, .. } => geometry.capture_origin,
            Self::Desktop { bounds, .. } => [bounds[0], bounds[1]],
        }
    }

    pub fn matches_target(&self, target: ViewTarget) -> bool {
        match (self, target) {
            (Self::Window { window_id: a, .. }, ViewTarget::Window { window_id: b, .. }) => *a == b,
            (Self::Desktop { display_id: a, .. }, ViewTarget::Desktop { display_id: b }) => *a == b,
            _ => false,
        }
    }

    pub fn layout_revision(&self) -> u64 {
        match self {
            Self::Window { geometry, .. } => geometry.layout_revision,
            Self::Desktop { revision, .. } => *revision,
        }
    }

    pub fn window(&self) -> Option<(u64, &Geometry, &[SurfaceMapping])> {
        match self {
            Self::Window {
                window_id,
                geometry,
                surfaces,
            } => Some((*window_id, geometry, surfaces)),
            Self::Desktop { .. } => None,
        }
    }

    pub fn surfaces(&self) -> &[SurfaceMapping] {
        match self {
            Self::Window { surfaces, .. } => surfaces,
            Self::Desktop { .. } => &[],
        }
    }

    pub fn validate(&self, size: [u32; 2]) -> Result<()> {
        ensure!(
            size.iter().all(|n| *n > 0 && *n <= 16384),
            "invalid mapping extent"
        );
        match self {
            Self::Window {
                window_id,
                geometry,
                surfaces,
            } => {
                ensure!(*window_id != 0, "zero root window identity");
                for rectangle in [geometry.window, geometry.client] {
                    ensure!(
                        rectangle[2] > rectangle[0] && rectangle[3] > rectangle[1],
                        "empty or inverted video geometry"
                    );
                }
                validate_surfaces(surfaces, geometry.capture_origin)?;
                ensure!(
                    surfaces
                        .iter()
                        .any(|surface| surface.window_id == *window_id),
                    "composed picture is missing its root window"
                );
            }
            Self::Desktop {
                display_id,
                revision,
                bounds,
                dpi,
            } => {
                ensure!(
                    *display_id != 0 && *revision != 0 && *dpi != 0,
                    "invalid display identity or revision"
                );
                ensure!(
                    (0..2).all(|axis| i64::from(bounds[axis + 2]) - i64::from(bounds[axis])
                        == i64::from(size[axis])),
                    "display bounds differ from captured extent"
                );
            }
        }
        Ok(())
    }
}

/// Metadata that must travel with exactly one video picture.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VideoHeader {
    /// Window mapping incarnation owned by the current connection.
    pub attachment: u64,
    /// Host-owned geometry binding used to validate pointer coordinates.
    pub mapping_id: u64,
    /// Exact source, composition and input routing associated with these pixels.
    pub mapping: ViewMapping,
    /// Logical video stream identity.
    pub stream_id: u64,
    /// Encoder incarnation, incremented on resize or recreation.
    pub generation: u64,
    /// Nonzero picture sequence within this generation.
    pub sequence: u64,
    /// Visible picture extent, before H.264 padding.
    pub size: [u32; 2],
    /// Nominal frame-rate numerator and denominator.
    pub frame_rate: [u32; 2],
    /// Nonnegative presentation timestamp, in 100 ns units.
    pub timestamp_100ns: i64,
    /// Original WGC capture time. Re-presenting stable pixels retains this value
    /// while presentation time advances; it does not claim newly sampled pixels.
    pub capture_timestamp_100ns: i64,
    /// Positive duration, in 100 ns units.
    pub duration_100ns: i64,
    /// IDR containing SPS and PPS (or HEVC IRAP containing VPS, SPS and PPS);
    /// verified against the access unit.
    pub keyframe: bool,
    /// Compressed video bitstream codec. Omitted on the wire for H.264.
    #[serde(default, skip_serializing_if = "VideoCodec::is_h264")]
    pub codec: VideoCodec,
}

/// A bounded, complete access unit. Alpha is raw after reading and before writing;
/// wire framing chooses lossless LZ4 or raw bytes, whichever is smaller.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoFrame {
    /// Stream, presentation and coordinate metadata.
    pub header: VideoHeader,
    /// One Annex B H.264 picture, without JSON/base64 expansion.
    pub h264: Vec<u8>,
    /// Exact visible alpha plane, or `None` for fully opaque content.
    pub alpha: Option<Vec<u8>>,
}

impl VideoHeader {
    /// Validate size/identity/timing before accepting or allocating a payload.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [
                self.attachment,
                self.mapping_id,
                self.stream_id,
                self.generation,
                self.sequence
            ]
            .iter()
            .all(|id| *id != 0),
            "zero video identity"
        );
        ensure!(
            self.size.iter().all(|&n| n > 0 && n <= 16384),
            "invalid video dimensions"
        );
        ensure!(
            self.frame_rate.iter().all(|&n| n != 0),
            "invalid video frame rate"
        );
        ensure!(
            u64::from(self.size[0]) * u64::from(self.size[1]) * 4 <= MAX_IMAGE_BYTES as u64,
            "video image exceeds allocation limit"
        );
        ensure!(
            self.timestamp_100ns >= 0
                && self.capture_timestamp_100ns >= 0
                && self.duration_100ns > 0
                && self
                    .timestamp_100ns
                    .checked_add(self.duration_100ns)
                    .is_some(),
            "invalid video timing"
        );
        self.mapping.validate(self.size)?;
        Ok(())
    }
}

impl VideoFrame {
    /// Validate header and payload lengths without re-scanning the compressed
    /// bitstream's NAL headers. Use on trusted internal boundaries where the
    /// access unit was already validated by the encoder or wire reader.
    pub fn validate_envelope(&self) -> Result<()> {
        self.header.validate()?;
        let alpha_len = self.alpha.as_ref().map_or(0, Vec::len);
        validate_lengths(
            &self.header,
            self.h264.len(),
            alpha_len,
            alpha_len,
            u8::from(self.alpha.is_some()),
        )
    }

    /// Validate payload lengths and the recovery hint against actual NAL headers.
    /// This is elementary Annex B framing validation, not a full codec parser.
    pub fn validate(&self) -> Result<()> {
        self.validate_envelope()?;
        match self.header.codec {
            VideoCodec::H264 => validate_h264_nals(&self.h264, self.header.keyframe),
            VideoCodec::Hevc => validate_hevc_nals(&self.h264, self.header.keyframe),
        }
    }
}

fn validate_h264_nals(bytes: &[u8], expected_keyframe: bool) -> Result<()> {
    let mut types = [false; 32];
    let mut zeros = 0u8;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0 => zeros = zeros.saturating_add(1),
            1 if zeros >= 2 => {
                zeros = 0;
                if let Some(&nal) = bytes.get(index + 1) {
                    ensure!(nal & 0x80 == 0, "invalid H.264 forbidden bit");
                    types[usize::from(nal & 31)] = true;
                    index += 1;
                }
            }
            _ => zeros = 0,
        }
        index += 1;
    }
    ensure!(types[1] || types[5], "H.264 access unit has no picture");
    ensure!(
        expected_keyframe == types[5],
        "keyframe hint differs from actual H.264 NAL"
    );
    ensure!(
        !types[5] || (types[7] && types[8]),
        "IDR lacks recovery parameters"
    );
    Ok(())
}

fn validate_hevc_nals(bytes: &[u8], expected_keyframe: bool) -> Result<()> {
    let mut has_non_irap = false;
    let mut has_irap = false;
    let mut has_vps = false;
    let mut has_sps = false;
    let mut has_pps = false;
    let mut zeros = 0u8;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0 => zeros = zeros.saturating_add(1),
            1 if zeros >= 2 => {
                zeros = 0;
                if let Some(&b0) = bytes.get(index + 1) {
                    ensure!(
                        bytes.get(index + 2).is_some(),
                        "truncated HEVC NAL header"
                    );
                    ensure!(b0 & 0x80 == 0, "invalid HEVC forbidden bit");
                    let nal_type = (b0 >> 1) & 0x3F;
                    match nal_type {
                        0..=9 => has_non_irap = true,
                        16..=21 => has_irap = true,
                        32 => has_vps = true,
                        33 => has_sps = true,
                        34 => has_pps = true,
                        _ => {}
                    }
                    index += 2;
                }
            }
            _ => zeros = 0,
        }
        index += 1;
    }
    ensure!(has_non_irap || has_irap, "HEVC access unit has no picture");
    ensure!(
        expected_keyframe == has_irap,
        "keyframe hint differs from actual HEVC NAL"
    );
    ensure!(
        !has_irap || (has_vps && has_sps && has_pps),
        "HEVC IRAP lacks VPS/SPS/PPS recovery parameters"
    );
    Ok(())
}

fn validate_lengths(
    header: &VideoHeader,
    h264: usize,
    raw_alpha: usize,
    wire_alpha: usize,
    encoding: u8,
) -> Result<()> {
    ensure!(
        h264 > 0 && h264 <= MAX_FRAME_BYTES,
        "invalid H.264 payload length"
    );
    let pixels = u64::from(header.size[0]) * u64::from(header.size[1]);
    match encoding {
        0 => ensure!(
            raw_alpha == 0 && wire_alpha == 0,
            "opaque alpha must have no payload"
        ),
        1 => ensure!(
            raw_alpha as u64 == pixels && wire_alpha == raw_alpha,
            "raw alpha layout mismatch"
        ),
        2 => ensure!(
            raw_alpha as u64 == pixels && wire_alpha > 0 && wire_alpha < raw_alpha,
            "compressed alpha layout mismatch"
        ),
        _ => anyhow::bail!("unknown alpha encoding"),
    }
    ensure!(
        raw_alpha <= MAX_FRAME_BYTES.saturating_sub(h264),
        "decoded frame exceeds allocation limit"
    );
    ensure!(
        wire_alpha <= MAX_FRAME_BYTES.saturating_sub(h264),
        "wire frame exceeds allocation limit"
    );
    Ok(())
}

fn encode_alpha(alpha: &Option<Vec<u8>>) -> (u8, Vec<u8>, usize) {
    match alpha {
        None => (0, Vec::new(), 0),
        Some(raw) => {
            let packed = lz4_flex::block::compress(raw);
            if packed.len() < raw.len() {
                (2, packed, raw.len())
            } else {
                (1, raw.clone(), raw.len())
            }
        }
    }
}

fn encode_frame_prefix(
    frame: &VideoFrame,
    include_magic: bool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    frame.validate()?;
    let header = serde_json::to_vec(&frame.header)?;
    ensure!(
        header.len() <= MAX_HEADER_BYTES,
        "video header exceeds limit"
    );
    let (encoding, alpha, raw_len) = encode_alpha(&frame.alpha);
    let magic_len = if include_magic { MAGIC.len() } else { 0 };
    let mut prefix = Vec::with_capacity(magic_len + 17 + header.len());
    if include_magic {
        prefix.extend_from_slice(&MAGIC);
    }
    prefix.extend_from_slice(&(header.len() as u32).to_be_bytes());
    prefix.extend_from_slice(&(frame.h264.len() as u32).to_be_bytes());
    prefix.extend_from_slice(&(raw_len as u32).to_be_bytes());
    prefix.extend_from_slice(&(alpha.len() as u32).to_be_bytes());
    prefix.push(encoding);
    prefix.extend_from_slice(&header);
    Ok((prefix, alpha))
}

/// Write one frame to its own QUIC stream. The caller owns the transmission
/// deadline and must reset that stream on expiry; never reuse a partial stream.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &VideoFrame) -> Result<()> {
    let (prefix, alpha) = encode_frame_prefix(frame, true)?;
    writer.write_all(&prefix).await?;
    writer.write_all(&frame.h264).await?;
    if !alpha.is_empty() {
        writer.write_all(&alpha).await?;
    }
    Ok(())
}

/// Maximum slice size fed into `quinn::SendStream::write_all_chunks`.
/// `quinn-proto`'s `SendBuffer::buffered()` counts `unacked_len + front_trimmed`
/// until the entire `Bytes` chunk is ACKed; slicing large 250-450 KiB video
/// frames into zero-copy 16 KiB sub-slices releases `send_window` incrementally
/// as prefixes are ACKed instead of pinning whole frames on a single tail loss.
const QUINN_SEND_CHUNK_BYTES: usize = 16 * 1024;

fn push_sliced_chunks(out: &mut Vec<Bytes>, bytes: Bytes) {
    let mut offset = 0;
    let total = bytes.len();
    while offset < total {
        let end = (offset + QUINN_SEND_CHUNK_BYTES).min(total);
        out.push(bytes.slice(offset..end));
        offset = end;
    }
}

/// Write an owned frame onto a Quinn `SendStream` using zero-copy sliced
/// `write_all_chunks` so large frames release `SendBuffer` credit incrementally.
pub(crate) async fn write_frame_quinn(
    stream: &mut quinn::SendStream,
    frame: VideoFrame,
    include_magic: bool,
) -> Result<()> {
    let (prefix, alpha) = encode_frame_prefix(&frame, include_magic)?;
    let extra_chunks =
        frame.h264.len().div_ceil(QUINN_SEND_CHUNK_BYTES)
            + alpha.len().div_ceil(QUINN_SEND_CHUNK_BYTES);
    let mut chunks = Vec::with_capacity(1 + extra_chunks);
    chunks.push(Bytes::from(prefix));
    push_sliced_chunks(&mut chunks, Bytes::from(frame.h264));
    if !alpha.is_empty() {
        push_sliced_chunks(&mut chunks, Bytes::from(alpha));
    }
    stream.write_all_chunks(&mut chunks).await?;
    Ok(())
}

/// Read one frame. All lengths and dimensions are checked before payload
/// allocation/decompression; transport must bound read time and stream count.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<VideoFrame> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic).await?;
    ensure!(magic == MAGIC, "invalid video framing version");
    read_payload(reader).await
}

pub(crate) async fn read_payload<R: AsyncRead + Unpin>(reader: &mut R) -> Result<VideoFrame> {
    let mut fixed = [0u8; 17];
    reader.read_exact(&mut fixed).await?;
    read_payload_from_fixed(reader, fixed).await
}

pub(crate) async fn read_payload_after_first_byte<R: AsyncRead + Unpin>(
    reader: &mut R,
    first: u8,
) -> Result<VideoFrame> {
    let mut fixed = [0u8; 17];
    fixed[0] = first;
    reader.read_exact(&mut fixed[1..]).await?;
    read_payload_from_fixed(reader, fixed).await
}

async fn read_payload_from_fixed<R: AsyncRead + Unpin>(
    reader: &mut R,
    fixed: [u8; 17],
) -> Result<VideoFrame> {
    let header_len = u32::from_be_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]) as usize;
    let h264_len = u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
    let raw_len = u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]) as usize;
    let wire_len = u32::from_be_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
    let encoding = fixed[16];
    ensure!(
        header_len > 0 && header_len <= MAX_HEADER_BYTES,
        "invalid video metadata length"
    );
    let mut json = vec![0; header_len];
    reader.read_exact(&mut json).await?;
    let header: VideoHeader = serde_json::from_slice(&json).context("decode video header")?;
    header.validate()?;
    validate_lengths(&header, h264_len, raw_len, wire_len, encoding)?;
    let mut h264 = vec![0; h264_len];
    reader.read_exact(&mut h264).await?;
    let alpha = match encoding {
        0 => None,
        1 => {
            let mut payload = vec![0; wire_len];
            reader.read_exact(&mut payload).await?;
            Some(payload)
        }
        2 => {
            let mut payload = vec![0; wire_len];
            reader.read_exact(&mut payload).await?;
            let mut raw = vec![0; raw_len];
            let count =
                lz4_flex::block::decompress_into(&payload, &mut raw).context("decode alpha LZ4")?;
            ensure!(
                count == raw_len,
                "alpha decompression length differs from visible image"
            );
            Some(raw)
        }
        _ => unreachable!("validated alpha encoding"),
    };
    let frame = VideoFrame {
        header,
        h264,
        alpha,
    };
    frame.validate()?;
    Ok(frame)
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
