//! Server-initiated QUIC bidirectional stream framing for one Windows
//! `WebAuthN_Channel` dynamic virtual channel instance.

use anyhow::{Context, Result, ensure};
pub use quinn::Connection;
use quinn::{RecvStream, SendStream};
use std::time::Duration;

pub const MAGIC: &[u8; 4] = b"ARPK";
pub const MAX_PACKET_BYTES: usize = 128 * 1024;
pub const MAX_CONCURRENT_CHANNELS: usize = 16;

const MAGIC_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_CONTINUATION_TIMEOUT: Duration = Duration::from_secs(10);

/// One dynamic WebAuthn virtual channel bound to a single QUIC bidi stream.
/// Dropping an unfinished stream resets both directions so any in-flight
/// ceremony on the client revokes immediately.
pub struct Stream {
    pub send: SendStream,
    pub recv: RecvStream,
    complete: bool,
}

impl Stream {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let (send, recv) = connection.open_bi().await?;
        let mut stream = Self {
            send,
            recv,
            complete: false,
        };
        stream.send.set_priority(-5)?;
        stream.send.write_all(MAGIC).await?;
        Ok(stream)
    }

    pub(crate) fn from_accepted(send: SendStream, recv: RecvStream) -> Result<Self> {
        send.set_priority(-5)?;
        Ok(Self {
            send,
            recv,
            complete: false,
        })
    }

    pub async fn accept(connection: &Connection) -> Result<Self> {
        let (send, mut recv) = connection.accept_bi().await?;
        let mut magic = [0u8; 4];
        tokio::time::timeout(MAGIC_TIMEOUT, recv.read_exact(&mut magic))
            .await
            .context("passkey stream header deadline expired")??;
        ensure!(&magic == MAGIC, "unrecognized passkey stream magic");
        Self::from_accepted(send, recv)
    }

    pub async fn write_packet(&mut self, payload: &[u8]) -> Result<()> {
        ensure!(
            !payload.is_empty() && payload.len() <= MAX_PACKET_BYTES,
            "invalid passkey packet length"
        );
        let len = (payload.len() as u32).to_be_bytes();
        self.send.write_all(&len).await?;
        self.send.write_all(payload).await?;
        Ok(())
    }

    /// Idle wait before the first framing byte is permitted while a local consent
    /// or Windows WebAuthn dialog is active; once the first byte arrives, the
    /// complete frame must arrive within `FRAME_CONTINUATION_TIMEOUT`.
    pub async fn read_packet(&mut self) -> Result<Option<Vec<u8>>> {
        let mut first = [0u8; 1];
        let Some(read) = self.recv.read(&mut first).await? else {
            return Ok(None);
        };
        if read == 0 {
            return Ok(None);
        }
        tokio::time::timeout(FRAME_CONTINUATION_TIMEOUT, async {
            let mut prefix = [first[0], 0, 0, 0];
            self.recv.read_exact(&mut prefix[1..]).await?;
            let count = u32::from_be_bytes(prefix) as usize;
            ensure!(
                count > 0 && count <= MAX_PACKET_BYTES,
                "invalid passkey packet length"
            );
            let mut bytes = vec![0u8; count];
            self.recv.read_exact(&mut bytes).await?;
            Ok(Some(bytes))
        })
        .await
        .context("passkey packet receive deadline expired")?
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
