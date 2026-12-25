use super::{ABANDONED, Connection, RecvStream, SendStream};
use crate::{
    audio::{self, AudioPacket, PcmFrame},
    media::{self, VideoFrame},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

/// One complete, validated frame from a server-initiated unidirectional stream.
#[derive(Debug)]
pub enum MediaPacket {
    Video(VideoFrame),
    Audio(AudioPacket),
    DragFeedback(crate::drag_feedback::Packet),
}

enum Payload<'a> {
    Video {
        frame: &'a VideoFrame,
        priority: i32,
    },
    DragFeedback(&'a crate::drag_feedback::Packet),
    Audio(&'a PcmFrame),
    AppAudio(&'a AudioPacket),
}

#[derive(Clone)]
pub struct MediaSender {
    pub(super) connection: Connection,
    pub(super) credit: Arc<Semaphore>,
}

impl MediaSender {
    pub async fn send_feedback(
        &self,
        packet: &crate::drag_feedback::Packet,
        deadline: Instant,
    ) -> Result<()> {
        start(
            &self.connection,
            &self.credit,
            Payload::DragFeedback(packet),
            deadline,
        )
        .await?
        .acknowledged()
        .await
    }
    /// Queue a complete video frame onto its own unidirectional QUIC stream and
    /// return the future awaiting transport acknowledgement. Dropping the
    /// returned future resets the stream; its credit and deadline remain in force
    /// until acknowledgement or cancellation.
    pub async fn start(
        &mut self,
        frame: &VideoFrame,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        self.start_with_priority(frame, true, deadline).await
    }

    /// Queue a video frame with explicit focus priority (`true` for the active
    /// view or full desktop, `false` for parked background views that must yield
    /// QUIC pacing and bandwidth to control, input, audio, and active video).
    pub async fn start_with_priority(
        &mut self,
        frame: &VideoFrame,
        high_priority: bool,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let priority = if high_priority { -2 } else { -4 };
        let transfer = start(
            &self.connection,
            &self.credit,
            Payload::Video { frame, priority },
            deadline,
        )
        .await?;
        Ok(transfer.acknowledged())
    }

    /// Wait for transport acknowledgement for a single video frame.
    pub async fn send(&mut self, frame: &VideoFrame, deadline: Instant) -> Result<()> {
        self.start(frame, deadline).await?.await
    }
}

#[derive(Clone)]
pub struct AudioSender {
    pub(super) connection: Connection,
    pub(super) credit: Arc<Semaphore>,
}

impl AudioSender {
    /// Send a negotiated 10 ms Opus packet as an unreliable QUIC datagram when
    /// negotiated by the peer and within the current path MTU. Returns
    /// `Ok(false)` when callers should fall back to a disposable uni-stream
    /// (for example PCM packets, older peers, or temporary MTU shrinkage).
    pub fn try_send_datagram(&self, frame: &AudioPacket) -> Result<bool> {
        let AudioPacket::Opus { .. } = frame else {
            return Ok(false);
        };
        let Some(max_size) = self.connection.max_datagram_size() else {
            return Ok(false);
        };
        let encoded = audio::encode_opus_datagram(frame)?;
        if encoded.len() > max_size {
            return Ok(false);
        }
        match self.connection.send_datagram(encoded.into()) {
            Ok(()) => Ok(true),
            Err(quinn::SendDatagramError::TooLarge)
            | Err(quinn::SendDatagramError::UnsupportedByPeer)
            | Err(quinn::SendDatagramError::Disabled) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Submit an explicitly negotiated APP packet with the shared audio credit.
    pub async fn start_app(
        &mut self,
        frame: &AudioPacket,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        Ok(start(
            &self.connection,
            &self.credit,
            Payload::AppAudio(frame),
            deadline,
        )
        .await?
        .acknowledged())
    }
    /// Thirty-two typical 10 ms WASAPI packets give concurrent mapped-APP audio
    /// streams comfortable in-flight headroom without coupling capture cadence
    /// to transport ACKs. Each packet keeps its original expiry and video has
    /// separate credit.
    pub const CAPACITY: usize = 32;

    /// Start packets in capture order on the producer task. After the complete
    /// payload is queued, the returned future may await its ACK independently.
    /// Dropping it resets the stream. Its credit and capture-relative deadline
    /// remain in force until acknowledgement or cancellation.
    pub async fn start(
        &mut self,
        frame: &PcmFrame,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let transfer = start(
            &self.connection,
            &self.credit,
            Payload::Audio(frame),
            deadline,
        )
        .await?;
        Ok(transfer.acknowledged())
    }
}

async fn start(
    connection: &Connection,
    credit: &Arc<Semaphore>,
    payload: Payload<'_>,
    deadline: Instant,
) -> Result<Transfer> {
    tokio::time::timeout_at(deadline.into(), async {
        let permit = credit.clone().acquire_owned().await?;
        ensure!(
            Instant::now() < deadline,
            "media transmission deadline expired"
        );
        let mut guard = SendGuard {
            stream: connection.open_uni().await?,
            complete: false,
        };
        match payload {
            Payload::DragFeedback(packet) => {
                guard.stream.set_priority(-1)?;
                crate::drag_feedback::write(&mut guard.stream, packet).await?;
            }
            Payload::Video { frame, priority } => {
                guard.stream.set_priority(priority)?;
                media::write_frame(&mut guard.stream, frame).await?;
            }
            Payload::Audio(frame) => {
                guard.stream.set_priority(-1)?;
                audio::write_frame(&mut guard.stream, frame).await?;
            }
            Payload::AppAudio(frame) => {
                guard.stream.set_priority(-1)?;
                audio::write_packet(&mut guard.stream, frame).await?;
            }
        }
        guard.stream.finish()?;
        Ok(Transfer {
            guard,
            _credit: permit,
            deadline,
        })
    })
    .await
    .context("media transmission deadline expired")?
}
struct Transfer {
    guard: SendGuard,
    _credit: OwnedSemaphorePermit,
    deadline: Instant,
}
impl Transfer {
    async fn acknowledged(mut self) -> Result<()> {
        let stopped = tokio::time::timeout_at(self.deadline.into(), self.guard.stream.stopped())
            .await
            .context("media transmission deadline expired")??;
        ensure!(stopped.is_none(), "receiver cancelled media frame");
        self.guard.complete = true;
        Ok(())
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

/// A single accept loop serves audio and every video attachment. Bound parallel
/// reads so an incomplete picture cannot delay all smaller or newer streams.
pub struct MediaReceiver {
    connection: Connection,
    reads: JoinSet<Result<MediaPacket>>,
}
impl MediaReceiver {
    pub(super) fn new(connection: Connection) -> Self {
        Self {
            connection,
            reads: JoinSet::new(),
        }
    }
    pub async fn recv_packet(&mut self) -> Result<MediaPacket> {
        self.next_packet(Duration::from_secs(10)).await
    }
    /// For sessions that have only requested video.
    pub async fn recv(&mut self) -> Result<VideoFrame> {
        self.recv_with_timeout(Duration::from_secs(10)).await
    }
    pub async fn recv_with_timeout(&mut self, timeout: Duration) -> Result<VideoFrame> {
        match self.next_packet(timeout).await? {
            MediaPacket::Video(frame) => Ok(frame),
            MediaPacket::Audio(_) | MediaPacket::DragFeedback(_) => {
                anyhow::bail!("unexpected media on a video-only receiver")
            }
        }
    }
    async fn next_packet(&mut self, timeout: Duration) -> Result<MediaPacket> {
        ensure!(!timeout.is_zero(), "frame timeout must be positive");
        loop {
            tokio::select! {
                biased;
                datagram = self.connection.read_datagram() => {
                    let bytes = datagram?;
                    return Ok(MediaPacket::Audio(audio::decode_opus_datagram(&bytes)?));
                }
                result = self.reads.join_next(), if !self.reads.is_empty() => {
                    return result.context("media reader ended")?.context("media reader panicked")?;
                }
                stream = self.connection.accept_uni(), if self.reads.len() < super::MEDIA_STREAMS => {
                    let guard = ReceiveGuard { stream: stream?, complete: false };
                    self.reads.spawn(read(guard, Instant::now() + timeout));
                }
            }
        }
    }
}

async fn read(mut guard: ReceiveGuard, deadline: Instant) -> Result<MediaPacket> {
    tokio::time::timeout_at(deadline.into(), async {
        let mut magic = [0; 4];
        guard.stream.read_exact(&mut magic).await?;
        let packet = match magic {
            crate::drag_feedback::MAGIC => {
                MediaPacket::DragFeedback(crate::drag_feedback::read(&mut guard.stream).await?)
            }
            media::MAGIC => MediaPacket::Video(media::read_payload(&mut guard.stream).await?),
            audio::MAGIC => MediaPacket::Audio(AudioPacket::Pcm(
                audio::read_payload(&mut guard.stream).await?,
            )),
            audio::OPUS_MAGIC => {
                MediaPacket::Audio(audio::read_opus_payload(&mut guard.stream).await?)
            }
            _ => anyhow::bail!("unknown media stream format"),
        };
        ensure!(
            guard.stream.read(&mut [0; 1]).await?.is_none(),
            "media stream has trailing bytes"
        );
        guard.complete = true;
        Ok(packet)
    })
    .await
    .context("media receive deadline expired")?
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
