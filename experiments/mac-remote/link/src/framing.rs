use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_JSON: usize = 64 * 1024;
pub const MAX_JPEG: usize = 16 * 1024 * 1024;
pub const MAX_PIXELS: u64 = 32 * 1024 * 1024;
pub const RECORD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct Frame {
    pub meta: Value,
    pub jpeg: Vec<u8>,
}

impl Frame {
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
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame> {
    let first = reader.read_u8().await.context("frame connection ended")?;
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
        let length = reader.read_u32().await? as usize;
        ensure!((3..=MAX_JPEG).contains(&length), "invalid JPEG length");
        let mut jpeg = vec![0; length];
        reader.read_exact(&mut jpeg).await?;
        ensure!(jpeg.starts_with(&[0xff, 0xd8, 0xff]), "frame is not JPEG");
        Ok(Frame { meta, jpeg })
    })
    .await
    .context("frame record deadline")?
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    validate_meta(&frame.meta)?;
    let meta = serde_json::to_vec(&frame.meta)?;
    ensure!(
        meta.len() <= MAX_JSON && (3..=MAX_JPEG).contains(&frame.jpeg.len()),
        "frame too large"
    );
    writer.write_u32(meta.len() as u32).await?;
    writer.write_all(&meta).await?;
    writer.write_u32(frame.jpeg.len() as u32).await?;
    writer.write_all(&frame.jpeg).await?;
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
