//! Bounded PCM and negotiated APP audio packets. No native codec dependency.
//! A packet is one disposable media stream; its identity never authorizes capture.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: [u8; 4] = *b"ARA1";
pub const OPUS_MAGIC: [u8; 4] = *b"ARO1";
/// Compact RFC 2198-style redundant Opus datagram carrying the primary 10 ms
/// frame plus up to 2 prior frames (`N-1`, `N-3`) in one single QUIC datagram
/// (< 920 bytes) so 1-to-3 packet Wi-Fi bursts recover bit-exactly with zero PLC.
pub const OPUS_RED_MAGIC: [u8; 4] = *b"ARO2";
const MAX_REDUNDANT_COPIES: usize = 2;
pub const OPUS_FRAMES: u32 = 480; // 10 ms at 48 kHz.
pub const OPUS_BYTES: usize = 240; // 192 kbit/s CBR, one packet per stream.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const FRAME_BYTES: usize = 4;
/// Reserved synthetic attachment identifier used for session-scoped microphone
/// uplink packets (`ARA1` / `ARO1` / `ARO2`) independent of any window attachment.
pub const SESSION_MICROPHONE_ATTACHMENT: u64 = 1u64 << 61;
/// Reserved synthetic attachment identifier used for session-wide global speaker
/// downlink (`SessionLoopback`), shared across Window mode and Full Desktop mode.
pub const SESSION_AUDIO_ATTACHMENT: u64 = 1u64 << 62;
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

/// Read either an `ARA1` PCM packet or an `ARO1` Opus10 packet from a uni-stream.
pub async fn read_packet(reader: &mut (impl AsyncRead + Unpin)) -> Result<AudioPacket> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic).await?;
    if magic == MAGIC {
        Ok(AudioPacket::Pcm(read_payload(reader).await?))
    } else if magic == OPUS_MAGIC {
        read_opus_payload(reader).await
    } else {
        anyhow::bail!("unrecognized audio stream magic");
    }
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

/// Compact redundant Opus copy carried inside an `ARO2` datagram alongside the
/// primary packet. Each copy shares the primary's `(attachment, generation,
/// frames, timestamp_valid)` and encodes only `(seq_delta, flags, 240B payload)`.
pub(crate) struct RedundantOpusCopy<'a> {
    pub seq_delta: u8,
    pub discontinuity: bool,
    pub silent: bool,
    pub payload: &'a [u8],
}

pub(crate) fn encode_opus_datagram_redundant(
    primary: &AudioPacket,
    copies: &[RedundantOpusCopy<'_>],
) -> Result<Vec<u8>> {
    if copies.is_empty() {
        return encode_opus_datagram(primary);
    }
    ensure!(
        copies.len() <= MAX_REDUNDANT_COPIES,
        "too many redundant Opus copies"
    );
    let AudioPacket::Opus { header, payload } = primary else {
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
    let total = OPUS_RED_MAGIC.len()
        + 1
        + 4
        + header_bytes.len()
        + OPUS_BYTES
        + copies.len() * (2 + OPUS_BYTES);
    let mut encoded = Vec::with_capacity(total);
    encoded.extend_from_slice(&OPUS_RED_MAGIC);
    encoded.push(copies.len() as u8);
    encoded.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    encoded.extend_from_slice(&header_bytes);
    encoded.extend_from_slice(payload);
    for copy in copies {
        ensure!(
            copy.seq_delta >= 1
                && u64::from(copy.seq_delta) < header.sequence
                && copy.payload.len() == OPUS_BYTES,
            "invalid redundant Opus copy"
        );
        let flags = u8::from(copy.discontinuity) | (u8::from(copy.silent) << 1);
        encoded.push(copy.seq_delta);
        encoded.push(flags);
        encoded.extend_from_slice(copy.payload);
    }
    Ok(encoded)
}

#[cfg(test)]
pub(crate) fn decode_opus_datagram(bytes: &[u8]) -> Result<AudioPacket> {
    let mut batch = decode_opus_datagram_batch(bytes)?;
    batch
        .pop()
        .ok_or_else(|| anyhow::anyhow!("empty audio datagram batch"))
}

/// Decode either a single-frame `ARO1` datagram or a redundant `ARO2` datagram,
/// returning all contained packets sorted oldest-sequence-first so receivers
/// recover lost bursts before advancing past the gap.
pub fn decode_opus_datagram_batch(bytes: &[u8]) -> Result<Vec<AudioPacket>> {
    ensure!(bytes.len() >= 8, "audio datagram truncated");
    if bytes[..4] == OPUS_MAGIC {
        let size =
            u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte header length")) as usize;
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
        return Ok(vec![AudioPacket::Opus {
            header,
            payload: bytes[payload_start..].to_vec(),
        }]);
    }
    ensure!(
        bytes[..4] == OPUS_RED_MAGIC && bytes.len() >= 9,
        "unrecognized audio datagram format"
    );
    let red_count = bytes[4] as usize;
    ensure!(
        (1..=MAX_REDUNDANT_COPIES).contains(&red_count),
        "invalid redundant Opus count"
    );
    let size = u32::from_le_bytes(bytes[5..9].try_into().expect("4-byte header length")) as usize;
    ensure!(
        (1..=MAX_HEADER_BYTES).contains(&size),
        "invalid audio header size"
    );
    let payload_start = 9 + size;
    let red_start = payload_start + OPUS_BYTES;
    let expected_len = red_start + red_count * (2 + OPUS_BYTES);
    ensure!(
        bytes.len() == expected_len,
        "redundant audio datagram extent mismatch"
    );
    let primary_header: PcmHeader = serde_json::from_slice(&bytes[9..payload_start])?;
    primary_header.validate()?;
    ensure!(
        primary_header.frames == OPUS_FRAMES,
        "invalid negotiated Opus duration"
    );
    let mut packets = Vec::with_capacity(1 + red_count);
    for i in 0..red_count {
        let off = red_start + i * (2 + OPUS_BYTES);
        let seq_delta = bytes[off];
        let flags = bytes[off + 1];
        ensure!(
            seq_delta >= 1 && u64::from(seq_delta) < primary_header.sequence,
            "invalid redundant Opus sequence delta"
        );
        let delta_u64 = u64::from(seq_delta);
        let copy_header = PcmHeader {
            attachment: primary_header.attachment,
            generation: primary_header.generation,
            sequence: primary_header.sequence - delta_u64,
            frames: OPUS_FRAMES,
            device_position: primary_header
                .device_position
                .saturating_sub(delta_u64 * u64::from(OPUS_FRAMES)),
            qpc_100ns: primary_header.qpc_100ns.saturating_sub(delta_u64 * 100_000),
            timestamp_valid: primary_header.timestamp_valid,
            discontinuity: (flags & 1) != 0,
            silent: (flags & 2) != 0,
        };
        copy_header.validate()?;
        packets.push(AudioPacket::Opus {
            header: copy_header,
            payload: bytes[off + 2..off + 2 + OPUS_BYTES].to_vec(),
        });
    }
    packets.push(AudioPacket::Opus {
        header: primary_header,
        payload: bytes[payload_start..red_start].to_vec(),
    });
    packets.sort_by_key(|p| p.header().sequence);
    Ok(packets)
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

    #[test]
    fn redundant_opus_datagram_roundtrips_sorted_and_rejects_corruption() {
        let primary = AudioPacket::Opus {
            header: PcmHeader {
                attachment: 7,
                generation: 2,
                sequence: 10,
                frames: OPUS_FRAMES,
                device_position: 10 * u64::from(OPUS_FRAMES),
                qpc_100ns: 1_000_000,
                timestamp_valid: true,
                discontinuity: false,
                silent: false,
            },
            payload: vec![0xAA; OPUS_BYTES],
        };
        let copy_n3 = vec![0x33; OPUS_BYTES];
        let copy_n1 = vec![0x11; OPUS_BYTES];
        let datagram = encode_opus_datagram_redundant(
            &primary,
            &[
                RedundantOpusCopy {
                    seq_delta: 3,
                    discontinuity: true,
                    silent: false,
                    payload: &copy_n3,
                },
                RedundantOpusCopy {
                    seq_delta: 1,
                    discontinuity: false,
                    silent: true,
                    payload: &copy_n1,
                },
            ],
        )
        .unwrap();
        assert_eq!(&datagram[..4], b"ARO2");
        assert!(
            datagram.len() < 1000,
            "3-frame ARO2 datagram must fit comfortably below Tailscale 1180B MTU"
        );

        let batch = decode_opus_datagram_batch(&datagram).unwrap();
        assert_eq!(batch.len(), 3);
        let seqs: Vec<u64> = batch.iter().map(|p| p.header().sequence).collect();
        assert_eq!(seqs, vec![7, 9, 10]);
        assert!(batch[0].header().discontinuity);
        assert_eq!(
            batch[0].header().device_position,
            7 * u64::from(OPUS_FRAMES)
        );
        assert!(batch[1].header().silent);
        assert_eq!(batch[2], primary);

        // Truncated or extra trailing bytes must be rejected.
        assert!(decode_opus_datagram_batch(&datagram[..datagram.len() - 1]).is_err());
        let mut extra = datagram.clone();
        extra.push(0);
        assert!(decode_opus_datagram_batch(&extra).is_err());
    }
}
