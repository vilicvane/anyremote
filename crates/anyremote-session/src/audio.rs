//! Bounded PCM and negotiated APP audio packets. No native codec dependency.
//! A packet is one disposable media stream; its identity never authorizes capture.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: [u8; 4] = *b"ARA1";
pub const OPUS_MAGIC: [u8; 4] = *b"ARO1";
pub const OPUS_FRAMES: u32 = 480; // 10 ms at 48 kHz.
pub const OPUS_BYTES: usize = 240; // 192 kbit/s CBR, one packet per stream.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const FRAME_BYTES: usize = 4;
pub const MAX_FRAMES: u32 = 960;
pub const MAX_PCM_BYTES: usize = MAX_FRAMES as usize * FRAME_BYTES;
const MAX_HEADER_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioProfile {
    #[default]
    Pcm,
    Opus10,
}
impl AudioProfile {
    pub(crate) fn is_pcm(&self) -> bool {
        *self == Self::Pcm
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioPacket {
    Pcm(PcmFrame),
    Opus { header: PcmHeader, payload: Vec<u8> },
}
impl AudioPacket {
    pub fn header(&self) -> &PcmHeader {
        match self {
            Self::Pcm(frame) => &frame.header,
            Self::Opus { header, .. } => header,
        }
    }
    pub fn mark_discontinuity(&mut self) {
        match self {
            Self::Pcm(frame) => frame.header.discontinuity = true,
            Self::Opus { header, .. } => header.discontinuity = true,
        }
    }
}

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
    write_payload(writer, MAGIC, &frame.header, &frame.pcm).await
}

pub async fn write_packet(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &AudioPacket,
) -> Result<()> {
    match frame {
        AudioPacket::Pcm(pcm) => write_frame(writer, pcm).await,
        AudioPacket::Opus { header, payload } => {
            header.validate()?;
            ensure!(
                header.frames == OPUS_FRAMES && payload.len() == OPUS_BYTES,
                "invalid Opus10 packet extent"
            );
            write_payload(writer, OPUS_MAGIC, header, payload).await
        }
    }
}

async fn write_payload(
    writer: &mut (impl AsyncWrite + Unpin),
    magic: [u8; 4],
    header: &PcmHeader,
    payload: &[u8],
) -> Result<()> {
    let header = serde_json::to_vec(header)?;
    ensure!(header.len() <= MAX_HEADER_BYTES, "audio header too large");
    writer.write_all(&magic).await?;
    writer.write_u32_le(header.len() as u32).await?;
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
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
    let header = read_header(reader).await?;
    let mut pcm = vec![0; header.frames as usize * FRAME_BYTES];
    reader.read_exact(&mut pcm).await?;
    let frame = PcmFrame { header, pcm };
    frame.validate()?;
    Ok(frame)
}

pub(crate) fn encode_opus_datagram(frame: &AudioPacket) -> Result<Vec<u8>> {
    let AudioPacket::Opus { header, payload } = frame else {
        anyhow::bail!("audio datagram requires an Opus10 packet");
    };
    header.validate()?;
    ensure!(
        header.frames == OPUS_FRAMES && payload.len() == OPUS_BYTES,
        "invalid Opus10 packet extent"
    );
    let header_bytes = serde_json::to_vec(header)?;
    ensure!(
        header_bytes.len() <= MAX_HEADER_BYTES,
        "audio header too large"
    );
    let mut encoded = Vec::with_capacity(OPUS_MAGIC.len() + 4 + header_bytes.len() + payload.len());
    encoded.extend_from_slice(&OPUS_MAGIC);
    encoded.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    encoded.extend_from_slice(&header_bytes);
    encoded.extend_from_slice(payload);
    Ok(encoded)
}

pub(crate) fn decode_opus_datagram(bytes: &[u8]) -> Result<AudioPacket> {
    ensure!(
        bytes.len() >= OPUS_MAGIC.len() + 4 && bytes[..4] == OPUS_MAGIC,
        "unrecognized audio datagram format"
    );
    let size = u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte header length")) as usize;
    ensure!(
        (1..=MAX_HEADER_BYTES).contains(&size),
        "invalid audio header size"
    );
    let payload_start = 8 + size;
    ensure!(
        bytes.len() == payload_start + OPUS_BYTES,
        "audio datagram extent differs from negotiated Opus10 packet"
    );
    let header: PcmHeader = serde_json::from_slice(&bytes[8..payload_start])?;
    header.validate()?;
    ensure!(
        header.frames == OPUS_FRAMES,
        "invalid negotiated Opus duration"
    );
    Ok(AudioPacket::Opus {
        header,
        payload: bytes[payload_start..].to_vec(),
    })
}

pub(crate) async fn read_opus_payload(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<AudioPacket> {
    let header = read_header(reader).await?;
    ensure!(
        header.frames == OPUS_FRAMES,
        "invalid negotiated Opus duration"
    );
    let mut payload = vec![0; OPUS_BYTES];
    reader.read_exact(&mut payload).await?;
    Ok(AudioPacket::Opus { header, payload })
}
async fn read_header(reader: &mut (impl AsyncRead + Unpin)) -> Result<PcmHeader> {
    let size = reader.read_u32_le().await? as usize;
    ensure!(
        (1..=MAX_HEADER_BYTES).contains(&size),
        "invalid audio header size"
    );
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).await?;
    let header: PcmHeader = serde_json::from_slice(&bytes)?;
    header.validate()?;
    Ok(header)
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

    #[tokio::test]
    async fn bounded_opus_has_a_distinct_magic_and_exact_extent() {
        let mut header = packet().header;
        header.frames = OPUS_FRAMES;
        let packet = AudioPacket::Opus {
            header: header.clone(),
            payload: vec![16; OPUS_BYTES],
        };
        let mut encoded = Vec::new();
        write_packet(&mut encoded, &packet).await.unwrap();
        assert_eq!(&encoded[..4], b"ARO1");
        assert!(
            read_frame(&mut encoded.as_slice()).await.is_err(),
            "the PCM microphone reader must reject Opus"
        );
        assert_eq!(read_opus_payload(&mut &encoded[4..]).await.unwrap(), packet);
        assert!(
            read_opus_payload(&mut &encoded[4..encoded.len() - 1])
                .await
                .is_err()
        );
        let bad = AudioPacket::Opus {
            header: header.clone(),
            payload: vec![0; OPUS_BYTES + 1],
        };
        assert!(write_packet(&mut Vec::new(), &bad).await.is_err());

        let datagram = encode_opus_datagram(&packet).unwrap();
        assert_eq!(decode_opus_datagram(&datagram).unwrap(), packet);
        assert!(decode_opus_datagram(&datagram[..datagram.len() - 1]).is_err());
        let mut extra = datagram.clone();
        extra.push(0);
        assert!(decode_opus_datagram(&extra).is_err());
        assert!(encode_opus_datagram(&bad).is_err());
        let _ = header;
    }
}
