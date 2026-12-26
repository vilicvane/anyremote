//! Server-initiated QUIC bidirectional stream framing for a temporary Windows
//! UAC secure desktop (`WinSta0\Winlogon`) view.

use anyhow::{Context, Result, bail, ensure};
use quinn::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const MAGIC: &[u8; 4] = b"ARUC";
pub const MAX_FRAME_PACKET_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_EVENT_PACKET_BYTES: usize = 4 * 1024;
pub const MAX_DIMENSION: u32 = 8192;

const MAGIC_TIMEOUT: Duration = Duration::from_secs(5);
const PACKET_CONTINUATION_TIMEOUT: Duration = Duration::from_secs(10);

const FRAME_HEADER_BYTES: usize = 1 + 16 + 16;

/// One lossless BGRA keyframe or dirty-rectangle update from the remote
/// `WinSta0\Winlogon` UAC secure desktop monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerFrame {
    /// Physical desktop coordinates `[left, top, width, height]` of the captured monitor.
    pub monitor_bounds: [i32; 4],
    /// Updated rectangle `[x, y, width, height]` relative to `monitor_bounds`.
    pub dirty_rect: [u32; 4],
    /// True when `dirty_rect` covers the entire monitor `[0, 0, width, height]`.
    pub keyframe: bool,
    /// LZ4-compressed (`lz4_flex::compress_prepend_size`) top-down 32-bpp BGRA bytes.
    pub lz4_bgra: Vec<u8>,
}

impl ServerFrame {
    pub fn from_raw_bgra(
        monitor_bounds: [i32; 4],
        dirty_rect: [u32; 4],
        keyframe: bool,
        raw_bgra: &[u8],
    ) -> Result<Self> {
        let expected = validate_geometry(monitor_bounds, dirty_rect, keyframe)?;
        ensure!(
            raw_bgra.len() == expected,
            "raw UAC BGRA length {} does not match dirty rect ({expected})",
            raw_bgra.len()
        );
        let lz4_bgra = lz4_flex::compress_prepend_size(raw_bgra);
        ensure!(
            lz4_bgra.len() + FRAME_HEADER_BYTES <= MAX_FRAME_PACKET_BYTES,
            "compressed UAC frame exceeds packet limit"
        );
        Ok(Self {
            monitor_bounds,
            dirty_rect,
            keyframe,
            lz4_bgra,
        })
    }

    pub fn validate(&self) -> Result<usize> {
        ensure!(
            !self.lz4_bgra.is_empty()
                && self.lz4_bgra.len() + FRAME_HEADER_BYTES <= MAX_FRAME_PACKET_BYTES,
            "invalid compressed UAC frame size"
        );
        validate_geometry(self.monitor_bounds, self.dirty_rect, self.keyframe)
    }

    pub fn decompress_bgra(&self) -> Result<Vec<u8>> {
        let expected = self.validate()?;
        let uncompressed_prefix = self
            .lz4_bgra
            .get(..4)
            .ok_or_else(|| anyhow::anyhow!("truncated LZ4 size prefix"))?;
        let declared = u32::from_le_bytes([
            uncompressed_prefix[0],
            uncompressed_prefix[1],
            uncompressed_prefix[2],
            uncompressed_prefix[3],
        ]) as usize;
        ensure!(
            declared == expected,
            "UAC LZ4 uncompressed size {declared} disagrees with geometry ({expected})"
        );
        let raw = lz4_flex::decompress_size_prepended(&self.lz4_bgra)
            .map_err(|e| anyhow::anyhow!("decompress UAC frame: {e}"))?;
        ensure!(raw.len() == expected, "unexpected decompressed UAC length");
        Ok(raw)
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut out = Vec::with_capacity(FRAME_HEADER_BYTES + self.lz4_bgra.len());
        out.push(u8::from(self.keyframe));
        for v in self.monitor_bounds {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in self.dirty_rect {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.lz4_bgra);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() > FRAME_HEADER_BYTES && bytes.len() <= MAX_FRAME_PACKET_BYTES,
            "invalid UAC frame packet length"
        );
        let keyframe = match bytes[0] {
            0 => false,
            1 => true,
            other => bail!("invalid UAC keyframe flag {other}"),
        };
        let read_i32 = |offset: usize| {
            i32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        let read_u32 = |offset: usize| {
            u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        let monitor_bounds = [read_i32(1), read_i32(5), read_i32(9), read_i32(13)];
        let dirty_rect = [read_u32(17), read_u32(21), read_u32(25), read_u32(29)];
        let frame = Self {
            monitor_bounds,
            dirty_rect,
            keyframe,
            lz4_bgra: bytes[FRAME_HEADER_BYTES..].to_vec(),
        };
        frame.validate()?;
        Ok(frame)
    }
}

fn validate_geometry(
    monitor_bounds: [i32; 4],
    dirty_rect: [u32; 4],
    keyframe: bool,
) -> Result<usize> {
    let [_left, _top, mw, mh] = monitor_bounds;
    ensure!(
        mw > 0 && mh > 0 && (mw as u32) <= MAX_DIMENSION && (mh as u32) <= MAX_DIMENSION,
        "invalid UAC monitor dimensions {mw}x{mh}"
    );
    let [dx, dy, dw, dh] = dirty_rect;
    ensure!(
        dw > 0
            && dh > 0
            && dx.checked_add(dw).is_some_and(|r| r <= mw as u32)
            && dy.checked_add(dh).is_some_and(|b| b <= mh as u32),
        "UAC dirty rectangle lies outside monitor bounds"
    );
    if keyframe {
        ensure!(
            dx == 0 && dy == 0 && dw == mw as u32 && dh == mh as u32,
            "UAC keyframe must cover full monitor"
        );
    }
    (dw as usize)
        .checked_mul(dh as usize)
        .and_then(|px| px.checked_mul(4))
        .context("UAC BGRA byte count overflow")
}

/// User pointer and keyboard input routed to the verified `WinSta0\Winlogon`
/// UAC prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientEvent {
    PointerMove {
        x: i32,
        y: i32,
    },
    PointerButton {
        x: i32,
        y: i32,
        button: crate::Button,
        down: bool,
    },
    PointerWheel {
        x: i32,
        y: i32,
        delta: i16,
        horizontal: bool,
    },
    Key {
        virtual_key: u16,
        scan_code: u16,
        extended: bool,
        down: bool,
    },
    ReleaseAll,
}

impl ClientEvent {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_EVENT_PACKET_BYTES,
            "UAC input packet exceeds size limit"
        );
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_EVENT_PACKET_BYTES,
            "invalid UAC input packet length"
        );
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// Active UAC secure desktop QUIC bidirectional stream.
pub struct Stream {
    pub send: SendStream,
    pub recv: RecvStream,
    complete: bool,
}

impl Stream {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let (send, recv) = connection.open_bi().await?;
        let mut stream = Self::from_accepted(send, recv)?;
        stream.send.write_all(MAGIC).await?;
        Ok(stream)
    }

    pub(crate) fn from_accepted(send: SendStream, recv: RecvStream) -> Result<Self> {
        send.set_priority(-2)?;
        Ok(Self {
            send,
            recv,
            complete: false,
        })
    }

    pub async fn write_frame(&mut self, frame: &ServerFrame) -> Result<()> {
        let payload = frame.encode()?;
        write_raw(&mut self.send, &payload, MAX_FRAME_PACKET_BYTES).await
    }

    pub async fn read_frame(&mut self) -> Result<Option<ServerFrame>> {
        match read_raw(&mut self.recv, MAX_FRAME_PACKET_BYTES).await? {
            Some(bytes) => Ok(Some(ServerFrame::decode(&bytes)?)),
            None => Ok(None),
        }
    }

    pub async fn write_event(&mut self, event: &ClientEvent) -> Result<()> {
        let payload = event.encode()?;
        write_raw(&mut self.send, &payload, MAX_EVENT_PACKET_BYTES).await
    }

    pub async fn read_event(&mut self) -> Result<Option<ClientEvent>> {
        match read_raw(&mut self.recv, MAX_EVENT_PACKET_BYTES).await? {
            Some(bytes) => Ok(Some(ClientEvent::decode(&bytes)?)),
            None => Ok(None),
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        self.send.finish()?;
        self.complete = true;
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(1u32.into());
            let _ = self.recv.stop(1u32.into());
        }
    }
}

/// Demultiplexed server-initiated QUIC bidirectional stream.
pub enum ServerStream {
    Passkey(crate::passkey::Stream),
    Uac(Stream),
    ClipboardSync(crate::clipboard_sync::Stream),
    Video(crate::transport::VideoStreamReceiver),
}

impl ServerStream {
    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, mut recv) = connection.accept_bi().await?;
        let mut magic = [0u8; 4];
        tokio::time::timeout(MAGIC_TIMEOUT, recv.read_exact(&mut magic))
            .await
            .context("server stream magic deadline expired")??;
        match &magic {
            crate::passkey::MAGIC => Ok(Self::Passkey(crate::passkey::Stream::from_accepted(
                send, recv,
            )?)),
            MAGIC => Ok(Self::Uac(Stream::from_accepted(send, recv)?)),
            crate::clipboard_sync::MAGIC => Ok(Self::ClipboardSync(
                crate::clipboard_sync::Stream::from_accepted(send, recv)?,
            )),
            &crate::media::STREAM_MAGIC => Ok(Self::Video(
                crate::transport::VideoStreamReceiver::from_accepted(send, recv)?,
            )),
            _ => bail!("unrecognized server stream magic"),
        }
    }
}

async fn write_raw(send: &mut SendStream, payload: &[u8], max_bytes: usize) -> Result<()> {
    ensure!(
        !payload.is_empty() && payload.len() <= max_bytes,
        "invalid UAC packet length"
    );
    let len = (payload.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(payload).await?;
    Ok(())
}

async fn read_raw(recv: &mut RecvStream, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut first = [0u8; 1];
    let Some(read) = recv.read(&mut first).await? else {
        return Ok(None);
    };
    if read == 0 {
        return Ok(None);
    }
    tokio::time::timeout(PACKET_CONTINUATION_TIMEOUT, async {
        let mut prefix = [first[0], 0, 0, 0];
        recv.read_exact(&mut prefix[1..]).await?;
        let count = u32::from_be_bytes(prefix) as usize;
        ensure!(
            count > 0 && count <= max_bytes,
            "invalid UAC packet length {count}"
        );
        let mut bytes = vec![0u8; count];
        recv.read_exact(&mut bytes).await?;
        Ok(Some(bytes))
    })
    .await
    .context("UAC packet continuation deadline expired")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uac_server_frame_round_trips_and_enforces_bounds() {
        let raw = vec![0x42u8; 64 * 48 * 4];
        let frame = ServerFrame::from_raw_bgra([0, 0, 64, 48], [0, 0, 64, 48], true, &raw).unwrap();
        let encoded = frame.encode().unwrap();
        let decoded = ServerFrame::decode(&encoded).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(decoded.decompress_bgra().unwrap(), raw);

        // Delta rect inside monitor
        let delta_raw = vec![0x99u8; 16 * 12 * 4];
        let delta =
            ServerFrame::from_raw_bgra([-1920, 0, 64, 48], [8, 4, 16, 12], false, &delta_raw)
                .unwrap();
        let decoded_delta = ServerFrame::decode(&delta.encode().unwrap()).unwrap();
        assert_eq!(decoded_delta.decompress_bgra().unwrap(), delta_raw);

        // Keyframe cannot be partial
        assert!(
            ServerFrame::from_raw_bgra([0, 0, 64, 48], [8, 4, 16, 12], true, &delta_raw).is_err()
        );
        // Out-of-bounds dirty rect
        assert!(
            ServerFrame::from_raw_bgra([0, 0, 64, 48], [56, 0, 16, 12], false, &delta_raw).is_err()
        );
    }

    #[test]
    fn uac_client_event_round_trips() {
        for event in [
            ClientEvent::PointerMove { x: 400, y: 300 },
            ClientEvent::PointerButton {
                x: 400,
                y: 300,
                button: crate::Button::Left,
                down: true,
            },
            ClientEvent::Key {
                virtual_key: 0x1B,
                scan_code: 0x01,
                extended: false,
                down: true,
            },
            ClientEvent::ReleaseAll,
        ] {
            let encoded = event.encode().unwrap();
            assert_eq!(ClientEvent::decode(&encoded).unwrap(), event);
        }
    }
}
