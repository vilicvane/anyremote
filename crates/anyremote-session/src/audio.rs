//! Bounded process-audio PCM packets. No codec, hardware or playback dependency.
//! A packet is one disposable media stream; its identity never authorizes capture.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: [u8; 4] = *b"ARA1";
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const FRAME_BYTES: usize = 4;
pub const MAX_FRAMES: u32 = 960;
pub const MAX_PCM_BYTES: usize = MAX_FRAMES as usize * FRAME_BYTES;
const MAX_HEADER_BYTES: usize = 1024;

/// Fixed format: signed 16-bit little-endian stereo at 48 kHz. Sequence gaps
/// mean lost audio; receivers discard stale generations instead of replaying.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcmHeader {
    pub attachment: u64,
    pub generation: u64,
    pub sequence: u64,
    pub frames: u32,
    pub device_position: u64,
    /// Source QPC time in 100 ns units; only usable when timestamp_valid.
    pub qpc_100ns: u64,
    pub timestamp_valid: bool,
    pub discontinuity: bool,
    pub silent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmFrame {
    pub header: PcmHeader,
    pub pcm: Vec<u8>,
}

impl PcmHeader {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.attachment != 0 && self.generation != 0 && self.sequence != 0,
            "zero audio identity"
        );
        ensure!(
            (1..=MAX_FRAMES).contains(&self.frames),
            "invalid audio packet extent"
        );
        ensure!(
            self.device_position
                .checked_add(u64::from(self.frames))
                .is_some(),
            "audio position overflow"
        );
        Ok(())
    }
}

impl PcmFrame {
    pub fn validate(&self) -> Result<()> {
        self.header.validate()?;
        ensure!(
            self.pcm.len() == self.header.frames as usize * FRAME_BYTES,
            "audio byte count differs from sample frames"
        );
        ensure!(
            !self.header.silent || self.pcm.iter().all(|sample| *sample == 0),
            "silent audio contains nonzero samples"
        );
        Ok(())
    }
}

pub async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), frame: &PcmFrame) -> Result<()> {
    frame.validate()?;
    let header = serde_json::to_vec(&frame.header)?;
    ensure!(header.len() <= MAX_HEADER_BYTES, "audio header too large");
    writer.write_all(&MAGIC).await?;
    writer.write_u32_le(header.len() as u32).await?;
    writer.write_all(&header).await?;
    writer.write_all(&frame.pcm).await?;
    Ok(())
}

pub async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<PcmFrame> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic).await?;
    ensure!(magic == MAGIC, "unrecognized PCM stream");
    read_payload(reader).await
}

/// Called by the single media dispatcher after consuming and checking MAGIC.
/// The transport verifies FIN and owns its timeout/reset guard.
pub async fn read_payload(reader: &mut (impl AsyncRead + Unpin)) -> Result<PcmFrame> {
    let size = reader.read_u32_le().await? as usize;
    ensure!(
        (1..=MAX_HEADER_BYTES).contains(&size),
        "invalid audio header size"
    );
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).await?;
    let header: PcmHeader = serde_json::from_slice(&bytes)?;
    header.validate()?;
    let mut pcm = vec![0; header.frames as usize * FRAME_BYTES];
    reader.read_exact(&mut pcm).await?;
    let frame = PcmFrame { header, pcm };
    frame.validate()?;
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet() -> PcmFrame {
        PcmFrame {
            header: PcmHeader {
                attachment: 3,
                generation: 4,
                sequence: 1,
                frames: 2,
                device_position: 10,
                qpc_100ns: 123,
                timestamp_valid: true,
                discontinuity: false,
                silent: false,
            },
            pcm: vec![0, 1, 2, 3, 4, 5, 6, 7],
        }
    }

    #[tokio::test]
    async fn exact_timing_samples_roundtrip_and_truncation_rejects() {
        let source = packet();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &source).await.unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).await.unwrap(), source);
        for length in 0..bytes.len() {
            assert!(read_frame(&mut &bytes[..length]).await.is_err());
        }
    }

    #[test]
    fn rejects_invalid_identity_extent_and_silence() {
        let mut source = packet();
        source.header.silent = true;
        assert!(source.validate().is_err());
        source.pcm.fill(0);
        assert!(source.validate().is_ok());
        source.header.frames = MAX_FRAMES + 1;
        assert!(source.validate().is_err());
        source.header.frames = 2;
        source.header.generation = 0;
        assert!(source.validate().is_err());
        source.header.generation = 4;
        source.header.device_position = u64::MAX;
        assert!(source.validate().is_err());
    }

    #[tokio::test]
    async fn oversize_header_rejects_before_allocating_or_reading_body() {
        let mut bytes = Vec::from(MAGIC);
        bytes.extend_from_slice(&((MAX_HEADER_BYTES + 1) as u32).to_le_bytes());
        assert!(read_frame(&mut bytes.as_slice()).await.is_err());
    }
}
