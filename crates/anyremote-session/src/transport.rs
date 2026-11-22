//! Authenticated QUIC with distinct control, input, and bounded media streams.
//!
//! Cancelling a control/input read or write retires that channel: a partially
//! consumed JSON frame cannot be resumed with a fresh call. Each media frame
//! uses a disposable stream; cancellation resets/stops only that stream.

mod tls;
pub use tls::{Identity, generate_identity_pair};

use crate::media::{VideoFrame, read_frame, write_frame};
use anyhow::{Context, Result, ensure};
use quinn::{Connection, Endpoint, RecvStream, SendStream, TransportConfig};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Semaphore,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ABANDONED: u32 = 1;
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024;

fn transport_config() -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        // Control and input remain open. One disposable lower-priority
        // bidirectional stream per explicit clipboard/file operation.
        .max_concurrent_bidi_streams(3u32.into())
        .max_concurrent_uni_streams(2u32.into())
        .send_window(16 * 1024 * 1024)
        .stream_receive_window((8u32 * 1024 * 1024).into())
        .receive_window((16u32 * 1024 * 1024).into())
        .datagram_receive_buffer_size(None)
        // Peer liveness only; these timers never batch input or media.
        .max_idle_timeout(Some(
            Duration::from_secs(30).try_into().expect("valid timeout"),
        ))
        .keep_alive_interval(Some(Duration::from_secs(10)));
    Arc::new(config)
}

pub struct Server {
    endpoint: Endpoint,
}
impl Server {
    pub fn bind(address: SocketAddr, identity: &Identity) -> Result<Self> {
        Ok(Self {
            endpoint: Endpoint::server(tls::server_config(identity)?, address)?,
        })
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }
    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"server stopped");
    }
    pub async fn accept(&self) -> Result<Link> {
        let incoming = self
            .endpoint
            .accept()
            .await
            .context("server endpoint closed")?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let connection = incoming.await.context("authenticate QUIC client")?;
            let mut guard = ConnectionGuard(Some(connection.clone()));
            let peer_id = tls::peer_identity(&connection)?;
            let mut channels = [None, None];
            for _ in 0..2 {
                let (send, mut recv) = connection.accept_bi().await?;
                let mut tag = [0; 4];
                recv.read_exact(&mut tag).await?;
                ensure!(
                    tag[..3] == [b'A', b'R', 1] && tag[3] < 2,
                    "unsupported channel/version"
                );
                let slot = &mut channels[usize::from(tag[3])];
                ensure!(slot.is_none(), "duplicate session channel");
                *slot = Some(Channel { send, recv });
            }
            guard.0 = None;
            Ok(Link {
                connection,
                control: channels[0].take().expect("validated control"),
                input: channels[1].take().expect("validated input"),
                peer_id,
                media_credit: Arc::new(Semaphore::new(1)),
                _endpoint: self.endpoint.clone(),
            })
        })
        .await
        .context("session handshake deadline expired")?
    }
}

pub struct Channel {
    pub send: SendStream,
    pub recv: RecvStream,
}
pub struct Link {
    pub connection: Connection,
    pub control: Channel,
    pub input: Channel,
    pub peer_id: String,
    media_credit: Arc<Semaphore>,
    _endpoint: Endpoint,
}
impl Link {
    pub fn media_sender(&self) -> MediaSender {
        MediaSender {
            connection: self.connection.clone(),
            credit: self.media_credit.clone(),
        }
    }
    pub fn media_receiver(&self) -> MediaReceiver {
        MediaReceiver {
            connection: self.connection.clone(),
        }
    }
}

pub async fn connect(address: SocketAddr, identity: &Identity) -> Result<Link> {
    let bind = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut endpoint = Endpoint::client(bind.parse()?)?;
    endpoint.set_default_client_config(tls::client_config(identity)?);
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let connection = endpoint
            .connect(address, tls::NAME)?
            .await
            .context("authenticate QUIC server")?;
        let mut guard = ConnectionGuard(Some(connection.clone()));
        let peer_id = tls::peer_identity(&connection)?;
        let (mut send, recv) = connection.open_bi().await?;
        send.write_all(&[b'A', b'R', 1, 0]).await?;
        let control = Channel { send, recv };
        let (mut send, recv) = connection.open_bi().await?;
        send.write_all(&[b'A', b'R', 1, 1]).await?;
        guard.0 = None;
        Ok(Link {
            connection,
            control,
            input: Channel { send, recv },
            peer_id,
            media_credit: Arc::new(Semaphore::new(1)),
            _endpoint: endpoint,
        })
    })
    .await
    .context("connect deadline expired")?
}

struct ConnectionGuard(Option<Connection>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(connection) = &self.0 {
            connection.close(ABANDONED.into(), b"incomplete handshake");
        }
    }
}

pub async fn write_message<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(
        bytes.len() <= MAX_MESSAGE_BYTES,
        "session message exceeds limit"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    Ok(())
}
pub async fn read_message<R: AsyncRead + Unpin, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    read_message_with_timeout(reader, Duration::from_secs(10)).await
}

/// Idle is allowed; after the first framing byte arrives the rest must complete
/// within the deadline. On failure retire the channel, since framing is partial.
pub async fn read_message_with_timeout<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    message_timeout: Duration,
) -> Result<T> {
    ensure!(
        !message_timeout.is_zero(),
        "message timeout must be positive"
    );
    let first = reader.read_u8().await?;
    tokio::time::timeout(message_timeout, async {
        let mut prefix = [first, 0, 0, 0];
        reader.read_exact(&mut prefix[1..]).await?;
        let count = u32::from_be_bytes(prefix) as usize;
        ensure!(
            count > 0 && count <= MAX_MESSAGE_BYTES,
            "invalid session message length"
        );
        let mut bytes = vec![0; count];
        reader.read_exact(&mut bytes).await?;
        serde_json::from_slice(&bytes).context("decode session message")
    })
    .await
    .context("session message receive deadline expired")?
}

/// One outstanding media stream per Link, including all senders created from it.
pub struct MediaSender {
    connection: Connection,
    credit: Arc<Semaphore>,
}
impl MediaSender {
    /// Waits for transport acknowledgement, not decoder presentation. Receive
    /// windows bound unread bytes; the client must bound decoded queues and
    /// request IDR after loss. An error requires discarding dependent P pictures.
    pub async fn send(&mut self, frame: &VideoFrame, deadline: Instant) -> Result<()> {
        tokio::time::timeout_at(deadline.into(), async {
            let _credit = self.credit.acquire().await?;
            let stream = self.connection.open_uni().await?;
            let mut guard = SendGuard {
                stream,
                complete: false,
            };
            write_frame(&mut guard.stream, frame).await?;
            guard.stream.finish()?;
            ensure!(
                guard.stream.stopped().await?.is_none(),
                "receiver cancelled video frame"
            );
            guard.complete = true;
            Ok(())
        })
        .await
        .context("video transmission deadline expired")?
    }
}
struct SendGuard {
    stream: SendStream,
    complete: bool,
}
impl Drop for SendGuard {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.reset(ABANDONED.into());
        }
    }
}

pub struct MediaReceiver {
    connection: Connection,
}
impl MediaReceiver {
    /// Idle waits have no deadline; a started frame has a ten-second deadline.
    pub async fn recv(&mut self) -> Result<VideoFrame> {
        self.recv_with_timeout(Duration::from_secs(10)).await
    }
    pub async fn recv_with_timeout(&mut self, frame_timeout: Duration) -> Result<VideoFrame> {
        ensure!(!frame_timeout.is_zero(), "frame timeout must be positive");
        let stream = self.connection.accept_uni().await?;
        let mut guard = ReceiveGuard {
            stream,
            complete: false,
        };
        tokio::time::timeout(frame_timeout, async {
            let frame = read_frame(&mut guard.stream).await?;
            let mut tail = [0; 1];
            ensure!(
                guard.stream.read(&mut tail).await?.is_none(),
                "video stream has trailing bytes"
            );
            guard.complete = true;
            Ok(frame)
        })
        .await
        .context("video receive deadline expired")?
    }
}
struct ReceiveGuard {
    stream: RecvStream,
    complete: bool,
}
impl Drop for ReceiveGuard {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.stop(ABANDONED.into());
        }
    }
}
