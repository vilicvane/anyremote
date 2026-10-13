use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_JSON: usize = 64 * 1024;
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
pub const MAX_PIXELS: u64 = 32 * 1024 * 1024;
pub const RECORD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct Frame {
    pub meta: Value,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn codec(&self) -> &str {
        // Only validate_meta accepts the frozen JPEG bridge's exact legacy tag.
        self.meta["codec"].as_str().unwrap_or("jpeg")
    }

    pub fn dimensions(&self) -> [u32; 2] {
        [
            self.meta["width"].as_u64().unwrap() as u32,
            self.meta["height"].as_u64().unwrap() as u32,
        ]
    }
}

/// Idle is allowed. Once a record begins, bound its size and completion time.
/// Cancellation after the first byte retires the connection, never resumes a new read.
pub async fn read_json<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Value> {
    let first = reader.read_u8().await.context("JSON connection ended")?;
    tokio::time::timeout(RECORD_TIMEOUT, async {
        let mut bytes = Vec::with_capacity(1024);
        let mut byte = first;
        loop {
            if byte == b'\n' {
                break;
            }
            ensure!(bytes.len() < MAX_JSON, "JSON line exceeds 64 KiB");
            bytes.push(byte);
            byte = reader.read_u8().await.context("truncated JSON line")?;
        }
        let value: Value = serde_json::from_slice(&bytes).context("invalid JSON line")?;
        ensure!(value.is_object(), "JSON record must be an object");
        Ok(value)
    })
    .await
    .context("JSON record deadline")?
}

pub async fn write_json<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(
        value.is_object() && bytes.len() <= MAX_JSON,
        "invalid or oversized JSON object"
    );
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

fn validate_meta(meta: &Value) -> Result<()> {
    ensure!(meta["type"] == "frame", "expected frame metadata");
    let width = meta["width"].as_u64().context("missing frame width")?;
    let height = meta["height"].as_u64().context("missing frame height")?;
    ensure!(
        width > 0 && height > 0 && width <= 8192 && height <= 8192 && width * height <= MAX_PIXELS,
        "invalid frame dimensions"
    );
    ensure!(
        meta["seq"].as_u64().is_some_and(|n| n > 0),
        "invalid frame sequence"
    );
    ensure!(
        meta["mapping_id"].as_u64().is_some_and(|n| n > 0),
        "invalid mapping ID"
    );
    match meta["codec"].as_str() {
        Some("jpeg") => (),
        None if meta["encoding"] == "experimental_full_frame_jpeg_quality_0.8" => (),
        Some("h264") => {
            for key in ["codec_generation", "codec_sequence"] {
                ensure!(
                    meta[key].as_u64().is_some_and(|value| value > 0),
                    "invalid {key}"
                );
            }
            ensure!(
                meta["is_keyframe"].is_boolean(),
                "missing H264 keyframe flag"
            );
            let rate = meta["frame_rate"]
                .as_array()
                .filter(|rate| rate.len() == 2)
                .context("H264 frame rate must be [numerator, denominator]")?;
            let numerator = rate[0]
                .as_u64()
                .filter(|value| *value > 0 && *value <= u32::MAX as u64)
                .context("invalid H264 frame rate numerator")?;
            let denominator = rate[1]
                .as_u64()
                .filter(|value| *value > 0 && *value <= u32::MAX as u64)
                .context("invalid H264 frame rate denominator")?;
            ensure!(
                numerator <= denominator * 240,
                "H264 frame rate exceeds 240 fps"
            );
            ensure!(
                meta["pts_100ns"]
                    .as_u64()
                    .is_some_and(|value| value <= i64::MAX as u64),
                "invalid H264 presentation timestamp"
            );
            ensure!(
                meta["duration_100ns"]
                    .as_u64()
                    .is_some_and(|value| value > 0 && value <= i64::MAX as u64),
                "invalid H264 frame duration"
            );
            let coded_width = ((width + 15) / 16 * 16).max(48);
            let coded_height = ((height + 15) / 16 * 16).max(48);
            ensure!(
                meta["coded_width"].as_u64() == Some(coded_width)
                    && meta["coded_height"].as_u64() == Some(coded_height),
                "H264 coded dimensions must equal max(48, align16(visible))"
            );
            ensure!(
                coded_width * coded_height <= MAX_PIXELS,
                "H264 coded image exceeds pixel budget"
            );
        }
        _ => anyhow::bail!("unsupported frame codec"),
    }
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame> {
    Ok(read_frame_timed(reader).await?.0)
}

#[derive(Debug, Clone, Copy)]
pub struct FrameReadTiming {
    pub first_byte_ns: u64,
    pub complete_ns: u64,
}

/// Measurements use the receiving Rust process's private monotonic origin,
/// never the native encoder's Mach uptime or the sender's clock domain.
pub async fn read_frame_timed<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(Frame, FrameReadTiming)> {
    read_frame_observed(reader, |_| {}).await
}

/// Preserve validated identity metadata even if a subsequent payload read is
/// reset, times out, or fails validation. An invalid header remains unknown.
pub(crate) async fn read_frame_observed<R: AsyncRead + Unpin>(
    reader: &mut R,
    metadata_received: impl FnOnce(&Value),
) -> Result<(Frame, FrameReadTiming)> {
    let first = reader.read_u8().await.context("frame connection ended")?;
    let first_byte_ns = crate::transport::monotonic_ns();
    tokio::time::timeout(RECORD_TIMEOUT, async {
        let mut prefix = [first, 0, 0, 0];
        reader.read_exact(&mut prefix[1..]).await?;
        let length = u32::from_be_bytes(prefix) as usize;
        ensure!(
            length > 0 && length <= MAX_JSON,
            "invalid frame metadata length"
        );
        let mut json = vec![0; length];
        reader.read_exact(&mut json).await?;
        let meta: Value = serde_json::from_slice(&json)?;
        validate_meta(&meta)?;
        metadata_received(&meta);
        let length = reader.read_u32().await? as usize;
        ensure!(
            (3..=MAX_PAYLOAD).contains(&length),
            "invalid frame payload length"
        );
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).await?;
        let frame = Frame { meta, payload };
        validate_payload(&frame)?;
        Ok((
            frame,
            FrameReadTiming {
                first_byte_ns,
                complete_ns: crate::transport::monotonic_ns(),
            },
        ))
    })
    .await
    .context("frame record deadline")?
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    write_frame_with_metadata(writer, frame, &frame.meta).await
}

pub(crate) async fn write_frame_with_metadata<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
    metadata: &Value,
) -> Result<()> {
    validate_meta(metadata)?;
    validate_payload(frame)?;
    let meta = serde_json::to_vec(metadata)?;
    ensure!(
        meta.len() <= MAX_JSON && (3..=MAX_PAYLOAD).contains(&frame.payload.len()),
        "frame too large"
    );
    writer.write_u32(meta.len() as u32).await?;
    writer.write_all(&meta).await?;
    writer.write_u32(frame.payload.len() as u32).await?;
    writer.write_all(&frame.payload).await?;
    Ok(())
}

fn validate_payload(frame: &Frame) -> Result<()> {
    ensure!(
        (3..=MAX_PAYLOAD).contains(&frame.payload.len()),
        "invalid frame payload length"
    );
    if frame.codec() == "jpeg" {
        ensure!(
            frame.payload.starts_with(&[0xff, 0xd8, 0xff]),
            "frame is not JPEG"
        );
        return Ok(());
    }
    // The experiment carries one complete Annex B access unit. This validates
    // framing and random-access prerequisites, not the entire H264 bitstream.
    let data = &frame.payload;
    let prefix = |at: usize| {
        if data.get(at..at + 4) == Some(&[0, 0, 0, 1]) {
            Some(4)
        } else if data.get(at..at + 3) == Some(&[0, 0, 1]) {
            Some(3)
        } else {
            None
        }
    };
    let mut cursor = 0;
    let (mut sps, mut pps, mut idr, mut slice) = (false, false, false, false);
    while cursor < data.len() {
        let length = prefix(cursor).context("H264 access unit must use Annex B start codes")?;
        let header_at = cursor + length;
        let header = *data.get(header_at).context("empty H264 NAL unit")?;
        ensure!(header & 0x80 == 0, "H264 forbidden_zero_bit is set");
        let kind = header & 0x1f;
        ensure!((1..=12).contains(&kind), "unsupported H264 NAL unit type");
        match kind {
            1 => slice = true,
            5 => {
                idr = true;
                slice = true;
            }
            7 => sps = true,
            8 => pps = true,
            _ => (),
        }
        cursor = header_at + 1;
        while cursor < data.len() && prefix(cursor).is_none() {
            cursor += 1;
        }
    }
    ensure!(slice, "H264 access unit has no picture slice");
    ensure!(
        frame.meta["is_keyframe"].as_bool() == Some(idr),
        "H264 keyframe metadata disagrees with IDR NAL units"
    );
    ensure!(
        !idr || (sps && pps),
        "H264 IDR access unit must include SPS and PPS"
    );
    Ok(())
}

pub fn validate_request(value: &Value) -> Result<()> {
    ensure!(
        value["id"].as_u64().is_some_and(|n| n > 0),
        "request needs a nonzero u64 id"
    );
    ensure!(
        value["op"].as_str().is_some_and(|s| !s.is_empty()),
        "request needs op"
    );
    Ok(())
}
