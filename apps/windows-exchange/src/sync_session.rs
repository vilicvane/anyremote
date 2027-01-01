//! Symmetric QUIC coordinator for automatic bidirectional lazy clipboard sync.
//!
//! Shared identically by both `anyremote-windows-host` and `anyremote-debug-client`:
//! - Maintains one persistent bidirectional `ARC1` `Offers` stream carrying
//!   lightweight `OfferMessage::Offer` / `OfferMessage::Clear` announcements.
//! - Spawns disposable `ARC1` `FetchFormat` / `FetchFile` streams on demand
//!   when the local OS invokes `WM_RENDERFORMAT` or `IStream::Read`.
//! - Serves incoming `FetchFormat` / `FetchFile` requests from the local
//!   clipboard / verified local files only while authority is `allowed`.

use crate::{
    files,
    sync_native::LocalClipboardEvent,
    sync_worker::ClipboardSyncBackend,
    virtual_files::{RemoteByteStream, RemoteFetcher},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{
    clipboard_sync::{CHUNK_BYTES, ClipboardFormat, FetchReply, OfferMessage, Stream, StreamOpen},
    exchange::Connection,
    read_message, write_message,
};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
};

const FORMAT_HEADER_TIMEOUT: Duration = Duration::from_secs(20);
const FORMAT_CHUNK_TIMEOUT: Duration = Duration::from_secs(12);
const FILE_OPEN_TIMEOUT: Duration = Duration::from_secs(12);
const FILE_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const OFFERS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const OFFERS_RECONNECT_MIN_BACKOFF: Duration = Duration::from_millis(250);
const OFFERS_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(2);
const OFFERS_HEALTHY_DURATION: Duration = Duration::from_secs(2);

fn format_total_timeout(format: ClipboardFormat) -> Duration {
    match format {
        ClipboardFormat::Image => Duration::from_secs(120),
        ClipboardFormat::Text | ClipboardFormat::Html | ClipboardFormat::Rtf => {
            Duration::from_secs(20)
        }
    }
}
/// At most 2 concurrent bulk clipboard senders (each capped at 2 MiB by
/// `stream_receive_window`), leaving >= 4 MiB of the 8 MiB connection
/// `send_window` always free for Control, Input, Audio, and Video.
const MAX_CONCURRENT_BULK_SENDS: usize = 2;

struct LocalOfferTable {
    generation: u64,
    file_paths: Vec<Option<PathBuf>>,
}

struct Shared {
    connection: Connection,
    allowed: AtomicBool,
    backend: Arc<ClipboardSyncBackend>,
    local_files: Mutex<Option<LocalOfferTable>>,
    latest_local_offer: Mutex<Option<anyremote_session::clipboard_sync::ClipboardOffer>>,
    last_sent_seq: AtomicU64,
    outbound_offers: watch::Sender<(u64, OfferMessage)>,
    active_channel_cancel: Mutex<Option<oneshot::Sender<()>>>,
    bulk_send_permits: Arc<Semaphore>,
}

impl Shared {
    fn is_allowed(&self) -> bool {
        self.allowed.load(Ordering::Acquire) && self.connection.close_reason().is_none()
    }

    fn publish_outbound(&self, msg: OfferMessage) {
        self.outbound_offers.send_modify(|slot| {
            slot.0 = slot.0.saturating_add(1);
            slot.1 = msg;
        });
    }

    fn suppress_local_reannounce(&self) {
        *self
            .latest_local_offer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let mut observed_seq = 0;
        self.outbound_offers.send_if_modified(|slot| {
            observed_seq = slot.0;
            slot.1 = OfferMessage::Clear;
            false
        });
        self.last_sent_seq.fetch_max(observed_seq, Ordering::AcqRel);
    }
}

struct QuicRemoteFetcher {
    connection: Connection,
    runtime: tokio::runtime::Handle,
    allowed: Arc<AtomicBool>,
}

struct QuicByteStream {
    rx: mpsc::Receiver<Result<Option<Vec<u8>>>>,
    runtime: tokio::runtime::Handle,
    task: Option<JoinHandle<()>>,
    finished: bool,
}

impl RemoteByteStream for QuicByteStream {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        let rx = &mut self.rx;
        // Construct `tokio::time::timeout` INSIDE `async` so the timer
        // registers after `Handle::block_on` enters the Tokio runtime;
        // COM RPC threads calling `IStream::Read` have no Tokio context.
        match self
            .runtime
            .block_on(async { tokio::time::timeout(FILE_CHUNK_TIMEOUT, rx.recv()).await })
        {
            Ok(Some(Ok(Some(chunk)))) => Ok(Some(chunk)),
            Ok(Some(Ok(None))) => {
                self.finished = true;
                Ok(None)
            }
            Ok(None) => {
                self.finished = true;
                bail!("clipboard virtual file stream terminated unexpectedly")
            }
            Ok(Some(Err(err))) => {
                self.finished = true;
                Err(err)
            }
            Err(_) => {
                self.finished = true;
                if let Some(task) = self.task.take() {
                    task.abort();
                }
                bail!("clipboard virtual file stream timed out")
            }
        }
    }
}

impl Drop for QuicByteStream {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl RemoteFetcher for QuicRemoteFetcher {
    fn fetch_format(&self, generation: u64, format: ClipboardFormat) -> Result<Vec<u8>> {
        ensure!(
            self.allowed.load(Ordering::Acquire) && self.connection.close_reason().is_none(),
            "clipboard sync inactive"
        );
        let conn = self.connection.clone();
        let started = Instant::now();
        let total_deadline = started + format_total_timeout(format);
        let result = self.runtime.block_on(async move {
            let mut stream = tokio::time::timeout(
                FORMAT_HEADER_TIMEOUT,
                Stream::open(&conn, &StreamOpen::FetchFormat { generation, format }),
            )
            .await
            .context("clipboard format stream open timed out")??;
            stream.send_mut().finish()?;

            let header_wait =
                FORMAT_HEADER_TIMEOUT.min(total_deadline.saturating_duration_since(Instant::now()));
            let reply: FetchReply =
                tokio::time::timeout(header_wait, read_message(stream.recv_mut()))
                    .await
                    .context("clipboard format header timed out")??;
            let FetchReply::Ok { size } = reply else {
                bail!("peer declined or expired clipboard format");
            };
            ensure!(
                size > 0 && size <= format.max_bytes(),
                "fetched clipboard format size out of bounds"
            );

            let total = size as usize;
            let mut buf = vec![0u8; total];
            let mut read = 0usize;
            while read < total {
                let remaining = total_deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "clipboard format fetch exceeded total deadline"
                );
                let step = (total - read).min(CHUNK_BYTES);
                let chunk_wait = FORMAT_CHUNK_TIMEOUT.min(remaining);
                tokio::time::timeout(
                    chunk_wait,
                    stream.recv_mut().read_exact(&mut buf[read..read + step]),
                )
                .await
                .context("clipboard format chunk read timed out")??;
                read += step;
            }
            let eof_wait =
                FORMAT_CHUNK_TIMEOUT.min(total_deadline.saturating_duration_since(Instant::now()));
            ensure!(
                tokio::time::timeout(eof_wait, stream.recv_mut().read(&mut [0u8; 1]))
                    .await
                    .context("clipboard format EOF timed out")??
                    .is_none(),
                "trailing bytes in clipboard format reply"
            );
            stream.complete();
            Ok::<_, anyhow::Error>(buf)
        });
        match &result {
            Ok(bytes) => crate::diag!(
                "clipboard_sync fetch_format ok gen={generation} fmt={format:?} bytes={} ms={}",
                bytes.len(),
                started.elapsed().as_millis()
            ),
            Err(err) => crate::diag!(
                "clipboard_sync fetch_format err gen={generation} fmt={format:?} ms={}: {err:#}",
                started.elapsed().as_millis()
            ),
        }
        result
    }

    fn open_file_stream(
        &self,
        generation: u64,
        index: u32,
        offset: u64,
    ) -> Result<Box<dyn RemoteByteStream>> {
        ensure!(
            self.allowed.load(Ordering::Acquire) && self.connection.close_reason().is_none(),
            "clipboard sync inactive"
        );
        let conn = self.connection.clone();
        let (mut stream, remaining) = self.runtime.block_on(async move {
            tokio::time::timeout(FILE_OPEN_TIMEOUT, async {
                let mut stream = Stream::open(
                    &conn,
                    &StreamOpen::FetchFile {
                        generation,
                        index,
                        offset,
                    },
                )
                .await?;
                stream.send_mut().finish()?;
                let reply: FetchReply = read_message(stream.recv_mut()).await?;
                let FetchReply::Ok { size } = reply else {
                    bail!("peer declined or expired virtual file");
                };
                Ok::<_, anyhow::Error>((stream, size))
            })
            .await
            .context("virtual file open timed out")?
        })?;

        let (tx, rx) = mpsc::channel::<Result<Option<Vec<u8>>>>(8);
        let task = self.runtime.spawn(async move {
            let mut left = remaining;
            while left > 0 {
                let step = left.min(CHUNK_BYTES as u64) as usize;
                let mut buf = vec![0u8; step];
                match tokio::time::timeout(
                    FILE_CHUNK_TIMEOUT,
                    stream.recv_mut().read_exact(&mut buf),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        left -= step as u64;
                        if tx.send(Ok(Some(buf))).await.is_err() {
                            // Consumer dropped IStream -> drop resets QUIC stream immediately!
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        let _ = tx.send(Err(err.into())).await;
                        return;
                    }
                    Err(_) => {
                        let _ = tx
                            .send(Err(anyhow::anyhow!("virtual file chunk read timed out")))
                            .await;
                        return;
                    }
                }
            }
            stream.complete();
            let _ = tx.send(Ok(None)).await;
        });

        Ok(Box::new(QuicByteStream {
            rx,
            runtime: self.runtime.clone(),
            task: Some(task),
            finished: false,
        }))
    }
}

/// Active per-connection bidirectional lazy clipboard synchronization session.
/// Dropping stops the local clipboard listener, clears any active remote
/// clipboard placeholder, and shuts down background tasks.
#[derive(Clone)]
pub struct ClipboardSyncSession {
    shared: Arc<Shared>,
    allowed_flag: Arc<AtomicBool>,
    _guard: Arc<SessionGuard>,
}

struct SessionGuard {
    backend: Arc<ClipboardSyncBackend>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.backend.clear_remote();
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            task.abort();
        }
        self.backend.shutdown();
    }
}

impl ClipboardSyncSession {
    /// Starts client-side clipboard sync and opens the persistent `ARC1`
    /// `Offers` stream to the host.
    pub fn start_client(connection: Connection, initial_allowed: bool) -> Result<Self> {
        let session = Self::start_inner(connection.clone(), initial_allowed, None)?;
        let offer_task = spawn_client_offers_loop(connection, Arc::downgrade(&session.shared));
        session
            ._guard
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(offer_task);
        Ok(session)
    }

    /// Starts host-side clipboard sync (automatically delegating to the
    /// medium-integrity child worker when `anyremote-windows-host` holds
    /// `TokenUIAccess`). Incoming `Offers`, `FetchFormat`, and `FetchFile`
    /// streams arrive via [`Self::handle_incoming_stream`].
    pub fn start_host(
        connection: Connection,
        initial_allowed: bool,
        medium_worker_flag: &'static str,
    ) -> Result<Self> {
        Self::start_inner(connection, initial_allowed, Some(medium_worker_flag))
    }

    fn start_inner(
        connection: Connection,
        initial_allowed: bool,
        medium_worker_flag: Option<&'static str>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Handle::current();
        let allowed_flag = Arc::new(AtomicBool::new(initial_allowed));
        let fetcher = Arc::new(QuicRemoteFetcher {
            connection: connection.clone(),
            runtime: runtime.clone(),
            allowed: Arc::clone(&allowed_flag),
        });
        let (ev_tx, mut ev_rx) = mpsc::channel::<LocalClipboardEvent>(32);
        let backend = Arc::new(ClipboardSyncBackend::start(
            medium_worker_flag,
            fetcher,
            ev_tx,
        )?);

        let (outbound_offers, _) = watch::channel((0u64, OfferMessage::Clear));
        let shared = Arc::new(Shared {
            connection,
            allowed: AtomicBool::new(initial_allowed),
            backend: Arc::clone(&backend),
            local_files: Mutex::new(None),
            latest_local_offer: Mutex::new(None),
            last_sent_seq: AtomicU64::new(0),
            outbound_offers,
            active_channel_cancel: Mutex::new(None),
            bulk_send_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_BULK_SENDS)),
        });

        // Use a regular async task holding a `Weak<Shared>` rather than a
        // blocking thread holding `Arc<Shared>`, so dropping the session never
        // deadlocks `ClipboardSyncBackend` or `tokio::runtime::Runtime::drop`.
        let bridge_shared = Arc::downgrade(&shared);
        let bridge_task = tokio::spawn(async move {
            while let Some(event) = ev_rx.recv().await {
                let Some(shared) = bridge_shared.upgrade() else {
                    break;
                };
                match event {
                    LocalClipboardEvent::Offer { offer, file_paths } => {
                        *shared.local_files.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(LocalOfferTable {
                                generation: offer.generation,
                                file_paths,
                            });
                        *shared
                            .latest_local_offer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(offer.clone());
                        if shared.is_allowed() {
                            crate::diag!(
                                "clipboard_sync local_offer gen={} formats={:?} files={}",
                                offer.generation,
                                offer.formats,
                                offer.files.len()
                            );
                            shared.publish_outbound(OfferMessage::Offer(offer));
                        } else {
                            crate::diag!(
                                "clipboard_sync local_offer deferred (session disallowed) gen={} formats={:?} files={}",
                                offer.generation,
                                offer.formats,
                                offer.files.len()
                            );
                        }
                    }
                    LocalClipboardEvent::Cleared => {
                        *shared.local_files.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        *shared
                            .latest_local_offer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                        if shared.is_allowed() {
                            shared.publish_outbound(OfferMessage::Clear);
                        }
                    }
                }
            }
        });

        let guard = Arc::new(SessionGuard {
            backend,
            tasks: Mutex::new(vec![bridge_task]),
        });

        Ok(Self {
            shared,
            allowed_flag,
            _guard: guard,
        })
    }

    /// Updates session authorization dynamically (e.g. `RemoteAllowed` vs
    /// `LocalOnly` / locked / returning). Revocation clears any active remote
    /// clipboard placeholder immediately and notifies the peer to clear theirs.
    pub fn set_allowed(&self, allowed: bool) {
        self.allowed_flag.store(allowed, Ordering::Release);
        let previous = self.shared.allowed.swap(allowed, Ordering::AcqRel);
        if previous && !allowed {
            self.shared.backend.clear_remote();
            self.shared.publish_outbound(OfferMessage::Clear);
        } else if !previous && allowed {
            let pending = self
                .shared
                .latest_local_offer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(offer) = pending {
                crate::diag!(
                    "clipboard_sync republish deferred local_offer gen={} formats={:?} files={}",
                    offer.generation,
                    offer.formats,
                    offer.files.len()
                );
                self.shared.publish_outbound(OfferMessage::Offer(offer));
            }
        }
    }

    /// Handles one accepted `ARC1` bidirectional stream (`Offers`,
    /// `FetchFormat`, or `FetchFile`). Safe to call concurrently on spawned tasks.
    pub async fn handle_incoming_stream(&self, mut stream: Stream) -> Result<()> {
        let open = stream.read_open().await?;
        match open {
            StreamOpen::Offers => {
                let reason = run_offers_channel(Arc::clone(&self.shared), stream).await;
                if reason != "session ended" && self.shared.connection.close_reason().is_none() {
                    crate::diag!("clipboard_sync offers channel ended: {reason}");
                }
                Ok(())
            }
            StreamOpen::FetchFormat { generation, format } => {
                serve_fetch_format(&self.shared, stream, generation, format).await
            }
            StreamOpen::FetchFile {
                generation,
                index,
                offset,
            } => serve_fetch_file(&self.shared, stream, generation, index, offset).await,
        }
    }
}

fn spawn_client_offers_loop(
    connection: Connection,
    shared: std::sync::Weak<Shared>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = OFFERS_RECONNECT_MIN_BACKOFF;
        let mut logged_failure = false;
        loop {
            if connection.close_reason().is_some() {
                break;
            }
            let Some(active_shared) = shared.upgrade() else {
                break;
            };
            match Stream::open(&connection, &StreamOpen::Offers).await {
                Ok(stream) => {
                    let opened_at = Instant::now();
                    let reason = run_offers_channel(active_shared, stream).await;
                    let healthy = opened_at.elapsed() >= OFFERS_HEALTHY_DURATION;
                    if healthy {
                        backoff = OFFERS_RECONNECT_MIN_BACKOFF;
                        logged_failure = false;
                    }
                    if reason != "session ended"
                        && connection.close_reason().is_none()
                        && !logged_failure
                    {
                        crate::diag!("clipboard_sync offers channel ended: {reason}");
                        logged_failure = true;
                    }
                }
                Err(error) => {
                    if connection.close_reason().is_some() {
                        break;
                    }
                    if !logged_failure {
                        crate::diag!("clipboard_sync offers open failed: {error:#}");
                        logged_failure = true;
                    }
                }
            }
            if connection.close_reason().is_some() || shared.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(OFFERS_RECONNECT_MAX_BACKOFF);
        }
    })
}

async fn run_offers_channel(shared: Arc<Shared>, stream: Stream) -> &'static str {
    let (mut send, mut recv) = stream.into_parts();
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
    // Immediately drop any previous `oneshot::Sender` so an older
    // `run_offers_channel` exits right away. Exiting channels never touch this slot.
    drop(
        shared
            .active_channel_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(cancel_tx),
    );

    let mut rx = shared.outbound_offers.subscribe();
    if rx.borrow().0 > shared.last_sent_seq.load(Ordering::Acquire) {
        rx.mark_changed();
    }

    let reason = {
        let writer = async {
            loop {
                if rx.changed().await.is_err() {
                    return "session ended";
                }
                let (seq, msg) = rx.borrow_and_update().clone();
                if seq <= shared.last_sent_seq.load(Ordering::Acquire) {
                    continue;
                }
                match tokio::time::timeout(OFFERS_WRITE_TIMEOUT, write_message(&mut send, &msg))
                    .await
                {
                    Ok(Ok(())) => {
                        shared.last_sent_seq.fetch_max(seq, Ordering::AcqRel);
                    }
                    Ok(Err(_)) => return "write error",
                    Err(_) => return "write timed out",
                }
            }
        };

        let reader = async {
            loop {
                match read_message::<_, OfferMessage>(&mut recv).await {
                    Ok(msg) => {
                        if msg.validate().is_err() {
                            return "invalid offer message";
                        }
                        if !shared.is_allowed() {
                            continue;
                        }
                        match msg {
                            OfferMessage::Offer(offer) => {
                                crate::diag!(
                                    "clipboard_sync remote_offer gen={} formats={:?} files={}",
                                    offer.generation,
                                    offer.formats,
                                    offer.files.len()
                                );
                                shared.suppress_local_reannounce();
                                shared.backend.apply_remote_offer(offer);
                            }
                            OfferMessage::Clear => shared.backend.clear_remote(),
                        }
                    }
                    Err(_) => return "peer closed or read error",
                }
            }
        };

        tokio::select! {
            r = writer => r,
            r = reader => r,
            _ = cancel_rx => "replaced by newer offers channel",
        }
    };

    if reason == "session ended" {
        let _ = send.finish();
    } else {
        // Explicit RESET_STREAM prevents Quinn's Drop from implicitly sending
        // a clean FIN after a timed-out or partial frame.
        let _ = send.reset(0u32.into());
        let _ = recv.stop(0u32.into());
    }
    reason
}

async fn serve_fetch_format(
    shared: &Arc<Shared>,
    mut stream: Stream,
    generation: u64,
    format: ClipboardFormat,
) -> Result<()> {
    let started = Instant::now();
    let total_deadline = started + format_total_timeout(format);
    if !shared.is_allowed() {
        crate::diag!(
            "clipboard_sync serve_fetch_format denied (disallowed) gen={generation} fmt={format:?}"
        );
        write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
        stream.send_mut().finish()?;
        stream.complete();
        return Ok(());
    }
    let backend = Arc::clone(&shared.backend);
    let read_res =
        tokio::task::spawn_blocking(move || backend.read_local_format(generation, format)).await?;
    match read_res {
        Ok(bytes) if !bytes.is_empty() && bytes.len() as u64 <= format.max_bytes() => {
            let _bulk_permit = if format == ClipboardFormat::Image {
                tokio::select! {
                    permit = shared.bulk_send_permits.acquire() => {
                        Some(permit.context("clipboard bulk semaphore closed")?)
                    }
                    _ = stream.send_mut().stopped() => return Ok(()),
                }
            } else {
                None
            };
            if !shared.is_allowed() {
                write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
                stream.send_mut().finish()?;
                stream.complete();
                return Ok(());
            }
            write_message(
                stream.send_mut(),
                &FetchReply::Ok {
                    size: bytes.len() as u64,
                },
            )
            .await?;
            let mut offset = 0usize;
            while offset < bytes.len() {
                if !shared.is_allowed() {
                    return Ok(());
                }
                let remaining = total_deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "clipboard format send exceeded total deadline"
                );
                let end = (offset + CHUNK_BYTES).min(bytes.len());
                let chunk_wait = FORMAT_CHUNK_TIMEOUT.min(remaining);
                tokio::time::timeout(chunk_wait, stream.send_mut().write_all(&bytes[offset..end]))
                    .await
                    .context("clipboard format chunk send timed out")??;
                offset = end;
            }
            stream.send_mut().finish()?;
            stream.complete();
            crate::diag!(
                "clipboard_sync serve_fetch_format ok gen={generation} fmt={format:?} bytes={} ms={}",
                bytes.len(),
                started.elapsed().as_millis()
            );
        }
        Ok(bytes) => {
            crate::diag!(
                "clipboard_sync serve_fetch_format out_of_bounds gen={generation} fmt={format:?} bytes={}",
                bytes.len()
            );
            write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
            stream.send_mut().finish()?;
            stream.complete();
        }
        Err(err) => {
            crate::diag!(
                "clipboard_sync serve_fetch_format unavailable gen={generation} fmt={format:?} ms={}: {err:#}",
                started.elapsed().as_millis()
            );
            write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
            stream.send_mut().finish()?;
            stream.complete();
        }
    }
    Ok(())
}

async fn serve_fetch_file(
    shared: &Arc<Shared>,
    mut stream: Stream,
    generation: u64,
    index: u32,
    offset: u64,
) -> Result<()> {
    let path = if shared.is_allowed() {
        shared
            .local_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|table| table.generation == generation)
            .and_then(|table| table.file_paths.get(index as usize))
            .and_then(|opt| opt.clone())
    } else {
        None
    };

    let Some(path) = path else {
        write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
        stream.send_mut().finish()?;
        stream.complete();
        return Ok(());
    };

    let opened =
        tokio::task::spawn_blocking(move || files::open_verified_virtual_file(&path, offset))
            .await?;
    let Ok((std_file, remaining)) = opened else {
        write_message(stream.send_mut(), &FetchReply::Unavailable).await?;
        stream.send_mut().finish()?;
        stream.complete();
        return Ok(());
    };

    write_message(stream.send_mut(), &FetchReply::Ok { size: remaining }).await?;
    let _bulk_permit = if remaining > 0 {
        Some(tokio::select! {
            permit = shared.bulk_send_permits.acquire() => {
                permit.context("clipboard bulk semaphore closed")?
            }
            _ = stream.send_mut().stopped() => return Ok(()),
        })
    } else {
        None
    };
    let mut file = tokio::fs::File::from_std(std_file);
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut left = remaining;
    while left > 0 {
        if !shared.is_allowed() {
            return Ok(());
        }
        let step = left.min(CHUNK_BYTES as u64) as usize;
        file.read_exact(&mut buf[..step]).await?;
        tokio::time::timeout(
            FILE_CHUNK_TIMEOUT,
            stream.send_mut().write_all(&buf[..step]),
        )
        .await
        .context("virtual file chunk send timed out")??;
        left -= step as u64;
    }
    stream.send_mut().finish()?;
    stream.complete();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_worker::MockBackendState;
    use anyremote_session::{
        clipboard_sync::{ClientStream, ClipboardOffer},
        transport::{Identity, Server, connect, generate_identity_pair},
    };
    use std::fs;

    fn text_offer(generation: u64) -> ClipboardOffer {
        ClipboardOffer {
            generation,
            formats: vec![ClipboardFormat::Text],
            files: Vec::new(),
        }
    }

    fn make_mock_shared(connection: Connection) -> (Arc<Shared>, Arc<MockBackendState>) {
        let state = Arc::new(MockBackendState::default());
        let backend = Arc::new(ClipboardSyncBackend::Mock(Arc::clone(&state)));
        let (outbound_offers, _) = watch::channel((0u64, OfferMessage::Clear));
        let shared = Arc::new(Shared {
            connection,
            allowed: AtomicBool::new(true),
            backend,
            local_files: Mutex::new(None),
            latest_local_offer: Mutex::new(None),
            last_sent_seq: AtomicU64::new(0),
            outbound_offers,
            active_channel_cancel: Mutex::new(None),
            bulk_send_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_BULK_SENDS)),
        });
        (shared, state)
    }

    #[test]
    fn offers_channel_reconnects_after_reset_without_stale_swap_or_clearing_remote() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            generate_identity_pair(dir.path()).unwrap();
            let server_id = Identity::load(&dir.path().join("server.json")).unwrap();
            let client_id = Identity::load(&dir.path().join("client.json")).unwrap();
            let server = Server::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
            let addr = server.local_addr().unwrap();

            let (server_link, client_link) =
                tokio::try_join!(server.accept(), connect(addr, &client_id)).unwrap();
            let (host_shared, host_mock) = make_mock_shared(server_link.connection.clone());
            let (client_shared, client_mock) = make_mock_shared(client_link.connection.clone());

            // Publish an offer on host BEFORE the Offers stream opens (startup race).
            host_shared.publish_outbound(OfferMessage::Offer(text_offer(1)));

            let host_conn = server_link.connection.clone();
            let host_for_accept = Arc::clone(&host_shared);
            let host_accept_task = tokio::spawn(async move {
                while let Ok(ClientStream::ClipboardSync(mut stream)) =
                    ClientStream::accept(&host_conn).await
                {
                    let shared = Arc::clone(&host_for_accept);
                    tokio::spawn(async move {
                        if matches!(stream.read_open().await, Ok(StreamOpen::Offers)) {
                            run_offers_channel(shared, stream).await;
                        }
                    });
                }
            });

            let client_offer_task = spawn_client_offers_loop(
                client_link.connection.clone(),
                Arc::downgrade(&client_shared),
            );

            // Wait for startup-race offer gen=1 to arrive on client.
            let wait_for = |mock: &Arc<MockBackendState>, expected: &[u64]| {
                let mock = Arc::clone(mock);
                let expected = expected.to_vec();
                async move {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        let gens: Vec<u64> = mock
                            .applied_offers
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|o| o.generation)
                            .collect();
                        if gens == expected {
                            return;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for offers {expected:?}, got {gens:?}"
                        );
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            };

            wait_for(&client_mock, &[1]).await;

            // Simulate a mid-session Offers stream drop/reset by cancelling the active
            // host offers channel (which resets the QUIC stream). Wait for the client
            // to observe RESET_STREAM and drop its old channel (entering reconnect
            // backoff), then publish a new local copy on the client while disconnected.
            {
                let old_cancel = host_shared.active_channel_cancel.lock().unwrap().take();
                drop(old_cancel);
            }
            let reset_deadline = Instant::now() + Duration::from_secs(2);
            while !client_shared
                .active_channel_cancel
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(oneshot::Sender::is_closed)
            {
                assert!(
                    Instant::now() < reset_deadline,
                    "timed out waiting for client offers channel to observe RESET_STREAM"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            client_shared.publish_outbound(OfferMessage::Offer(text_offer(10)));

            // Client must automatically reopen Offers and deliver gen=10 to host,
            // while host must NOT re-send already-delivered gen=1 (zero swap!) and
            // neither side should wipe remote clipboard on channel reset.
            wait_for(&host_mock, &[10]).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                client_mock
                    .applied_offers
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|o| o.generation)
                    .collect::<Vec<_>>(),
                vec![1],
                "already-delivered host offer must not be re-announced after idle reconnect"
            );
            assert_eq!(client_mock.clear_count.load(Ordering::Acquire), 0);
            assert_eq!(host_mock.clear_count.load(Ordering::Acquire), 0);

            // Subsequent host copy after recovery must sync to client cleanly.
            host_shared.publish_outbound(OfferMessage::Offer(text_offer(2)));
            wait_for(&client_mock, &[1, 2]).await;

            // Opening a replacement Offers stream on the host WITHOUT resetting
            // the active stream must immediately drop the previous channel's
            // cancel sender and terminate/reset that old stream on the wire.
            let old_client_cancel_closed = || {
                client_shared
                    .active_channel_cancel
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
            };
            assert!(
                !old_client_cancel_closed(),
                "client offers channel should be live before replacement probe"
            );
            let replacement_stream = Stream::open(&client_link.connection, &StreamOpen::Offers)
                .await
                .unwrap();
            let replace_deadline = Instant::now() + Duration::from_secs(2);
            while !old_client_cancel_closed() {
                assert!(
                    Instant::now() < replace_deadline,
                    "opening a replacement Offers stream on host must immediately cancel the prior channel"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Reset the probe replacement stream and wait for the host to observe
            // it closing, then publish gen=3 so client's reconnect loop delivers it.
            let (mut r_send, mut r_recv) = replacement_stream.into_parts();
            let _ = r_send.reset(0u32.into());
            let _ = r_recv.stop(0u32.into());
            let host_reset_deadline = Instant::now() + Duration::from_secs(2);
            while !host_shared
                .active_channel_cancel
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(oneshot::Sender::is_closed)
            {
                assert!(
                    Instant::now() < host_reset_deadline,
                    "timed out waiting for host to observe probe stream reset"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            host_shared.publish_outbound(OfferMessage::Offer(text_offer(3)));
            wait_for(&client_mock, &[1, 2, 3]).await;

            client_offer_task.abort();
            host_accept_task.abort();
            server_link.connection.close(0u32.into(), b"test done");
            client_link.connection.close(0u32.into(), b"test done");
            server.close();
        });
    }

    #[test]
    fn describe_virtual_sources_collects_metadata_tree_and_verifies_offset_reads() {
        let dir = tempfile::Builder::new()
            .prefix("AnyRemoteSyncTest-")
            .tempdir()
            .unwrap();
        let sub = dir.path().join("资料");
        fs::create_dir(&sub).unwrap();
        let empty = sub.join("空目录");
        fs::create_dir(&empty).unwrap();
        let file_a = dir.path().join("notes.txt");
        let file_b = sub.join("report.bin");
        fs::write(&file_a, b"hello world").unwrap();
        let big: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        fs::write(&file_b, &big).unwrap();

        let (entries, paths) = files::describe_virtual_sources(&[file_a, sub]).unwrap();
        assert_eq!(entries.len(), paths.len());
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].rel_path, "notes.txt");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[0].size, 11);
        assert!(paths[0].is_some());

        assert_eq!(entries[1].rel_path, "资料");
        assert!(entries[1].is_dir);
        assert!(paths[1].is_none());

        let report_idx = entries
            .iter()
            .position(|e| e.rel_path == "资料/report.bin")
            .unwrap();
        assert_eq!(entries[report_idx].size, big.len() as u64);
        let report_path = paths[report_idx].as_ref().unwrap();

        let (mut f, rem) = files::open_verified_virtual_file(report_path, 70_000).unwrap();
        assert_eq!(rem as usize, big.len() - 70_000);
        let mut tail = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut tail).unwrap();
        assert_eq!(tail, big[70_000..]);
    }

    #[test]
    fn dropping_session_shuts_down_backend_and_runtime_without_deadlock() {
        let state = Arc::new(MockBackendState::default());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_ev_tx, mut ev_rx) = mpsc::channel::<LocalClipboardEvent>(8);
        rt.block_on(async {
            let backend = Arc::new(ClipboardSyncBackend::Mock(Arc::clone(&state)));
            let weak = Arc::downgrade(&backend);
            // Keep `_ev_tx` alive externally to simulate a backend thread holding
            // the sender until `shutdown()` runs; `SessionGuard::drop` must still
            // abort the async bridge task and shut down the backend immediately.
            let bridge = tokio::spawn(async move {
                while let Some(_ev) = ev_rx.recv().await {
                    if weak.upgrade().is_none() {
                        break;
                    }
                }
            });
            let guard = SessionGuard {
                backend,
                tasks: Mutex::new(vec![bridge]),
            };
            drop(guard);
        });
        assert!(state.shut_down.load(Ordering::Acquire));
        assert_eq!(state.clear_count.load(Ordering::Acquire), 1);
        let started = std::time::Instant::now();
        rt.shutdown_timeout(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "runtime shutdown stalled after dropping clipboard sync session"
        );
    }

    #[test]
    fn quic_virtual_file_stream_reads_and_seeks_from_non_tokio_thread() {
        use crate::virtual_files::{VirtualFileFormats, create_virtual_files_data_object};
        use windows::Win32::System::{
            Com::{
                DVASPECT_CONTENT, FORMATETC, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
                TYMED_ISTREAM,
            },
            Ole::ReleaseStgMedium,
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let dir = tempfile::Builder::new()
            .prefix("AnyRemoteVirtualQuicTest-")
            .tempdir()
            .unwrap();
        let file_path = dir.path().join("installer.bin");
        let payload: Vec<u8> = (0..300_000usize)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
            .collect();
        fs::write(&file_path, &payload).unwrap();
        let (entries, file_paths) = files::describe_virtual_sources(&[file_path]).unwrap();

        let (server, server_link, client_link, host_accept_task, fetcher) = rt.block_on(async {
            generate_identity_pair(dir.path()).unwrap();
            let server_id = Identity::load(&dir.path().join("server.json")).unwrap();
            let client_id = Identity::load(&dir.path().join("client.json")).unwrap();
            let server = Server::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
            let addr = server.local_addr().unwrap();

            let (server_link, client_link) =
                tokio::try_join!(server.accept(), connect(addr, &client_id)).unwrap();
            let (host_shared, _host_mock) = make_mock_shared(server_link.connection.clone());
            *host_shared.local_files.lock().unwrap() = Some(LocalOfferTable {
                generation: 7,
                file_paths,
            });

            let host_conn = server_link.connection.clone();
            let host_for_accept = Arc::clone(&host_shared);
            let host_accept_task = tokio::spawn(async move {
                while let Ok(ClientStream::ClipboardSync(mut stream)) =
                    ClientStream::accept(&host_conn).await
                {
                    let shared = Arc::clone(&host_for_accept);
                    tokio::spawn(async move {
                        if let Ok(StreamOpen::FetchFile {
                            generation,
                            index,
                            offset,
                        }) = stream.read_open().await
                        {
                            let _ =
                                serve_fetch_file(&shared, stream, generation, index, offset).await;
                        }
                    });
                }
            });

            let fetcher: Arc<dyn RemoteFetcher> = Arc::new(QuicRemoteFetcher {
                connection: client_link.connection.clone(),
                runtime: tokio::runtime::Handle::current(),
                allowed: Arc::new(AtomicBool::new(true)),
            });
            (server, server_link, client_link, host_accept_task, fetcher)
        });

        // Drive the COM `IDataObject` + `IStream` strictly from a plain OS thread
        // with NO Tokio runtime context (matching Windows COM RPC worker threads).
        let expected = payload.clone();
        std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "test thread must not have an active Tokio runtime context"
            );
            let formats = VirtualFileFormats::register().unwrap();
            let obj = create_virtual_files_data_object(7, entries, fetcher).unwrap();
            let content_fmt = FORMATETC {
                cfFormat: formats.file_contents,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: 0,
                tymed: TYMED_ISTREAM.0 as u32,
            };
            // SAFETY: local in-process COM object created on this thread.
            unsafe {
                let mut med = obj.GetData(&content_fmt).unwrap();
                let stream = (*med.u.pstm).clone().unwrap();

                let mut stat = STATSTG::default();
                stream.Stat(&mut stat, STATFLAG_NONAME).unwrap();
                assert_eq!(stat.cbSize, expected.len() as u64);

                let mut out = vec![0u8; expected.len()];
                let mut total = 0usize;
                while total < out.len() {
                    let mut got = 0u32;
                    let step = (out.len() - total).min(100_000) as u32;
                    let hr = stream.Read(out.as_mut_ptr().add(total).cast(), step, Some(&mut got));
                    assert!(hr.is_ok(), "IStream::Read failed: {hr:?}");
                    if got == 0 {
                        break;
                    }
                    total += got as usize;
                }
                assert_eq!(total, expected.len());
                assert_eq!(out, expected);

                let mut new_pos = 0u64;
                stream
                    .Seek(70_000, STREAM_SEEK_SET, Some(&mut new_pos))
                    .unwrap();
                assert_eq!(new_pos, 70_000);
                let mut tail = vec![0u8; 80_000];
                let mut got = 0u32;
                assert!(
                    stream
                        .Read(tail.as_mut_ptr().cast(), tail.len() as u32, Some(&mut got))
                        .is_ok()
                );
                assert_eq!(got as usize, tail.len());
                assert_eq!(tail, expected[70_000..150_000]);

                ReleaseStgMedium(&mut med);
            }
        })
        .join()
        .expect("non-Tokio COM reader thread must not panic");

        // Premature channel close (without EOF sentinel) must return an error,
        // never a silent truncated EOF.
        let (tx, rx) = mpsc::channel::<Result<Option<Vec<u8>>>>(1);
        drop(tx);
        let mut broken = QuicByteStream {
            rx,
            runtime: rt.handle().clone(),
            task: None,
            finished: false,
        };
        assert!(broken.next_chunk().is_err());

        host_accept_task.abort();
        server_link.connection.close(0u32.into(), b"test done");
        client_link.connection.close(0u32.into(), b"test done");
        server.close();
        rt.shutdown_timeout(Duration::from_secs(2));
    }

    #[test]
    fn deferred_local_offer_republishes_when_authority_reenables_and_chunked_image_fetch_round_trips()
     {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            generate_identity_pair(dir.path()).unwrap();
            let server_id = Identity::load(&dir.path().join("server.json")).unwrap();
            let client_id = Identity::load(&dir.path().join("client.json")).unwrap();
            let server = Server::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
            let addr = server.local_addr().unwrap();

            let (server_link, client_link) =
                tokio::try_join!(server.accept(), connect(addr, &client_id)).unwrap();
            let (host_shared, host_mock) = make_mock_shared(server_link.connection.clone());
            let (client_shared, _client_mock) = make_mock_shared(client_link.connection.clone());

            // Start client disallowed (simulating a brief UAC / desktop-switch
            // pause) and record a local image offer before authority returns.
            client_shared.allowed.store(false, Ordering::Release);
            let img_offer = ClipboardOffer {
                generation: 9,
                formats: vec![ClipboardFormat::Image],
                files: Vec::new(),
            };
            *client_shared.latest_local_offer.lock().unwrap() = Some(img_offer.clone());

            let host_conn = server_link.connection.clone();
            let host_for_accept = Arc::clone(&host_shared);
            let host_accept_task = tokio::spawn(async move {
                while let Ok(ClientStream::ClipboardSync(mut stream)) =
                    ClientStream::accept(&host_conn).await
                {
                    let shared = Arc::clone(&host_for_accept);
                    tokio::spawn(async move {
                        if matches!(stream.read_open().await, Ok(StreamOpen::Offers)) {
                            run_offers_channel(shared, stream).await;
                        }
                    });
                }
            });

            let client_offer_task = spawn_client_offers_loop(
                client_link.connection.clone(),
                Arc::downgrade(&client_shared),
            );

            // Re-enable authority via the same logic as `ClipboardSyncSession::set_allowed`.
            let prev = client_shared.allowed.swap(true, Ordering::AcqRel);
            assert!(!prev);
            if let Some(offer) = client_shared.latest_local_offer.lock().unwrap().clone() {
                client_shared.publish_outbound(OfferMessage::Offer(offer));
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let gens: Vec<u64> = host_mock
                    .applied_offers
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|o| o.generation)
                    .collect();
                if gens == vec![9] {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "deferred image offer was not republished on set_allowed(true): {gens:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // Exercise chunked (> CHUNK_BYTES) `FetchFormat(Image)` streaming
            // from client -> host via `QuicRemoteFetcher::fetch_format`.
            let large_png: Vec<u8> = (0..(CHUNK_BYTES * 3 + 1234))
                .map(|i| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xFF) as u8)
                .collect();
            let expected_png = large_png.clone();
            let client_conn = client_link.connection.clone();
            let client_serve_task = tokio::spawn(async move {
                if let Ok(anyremote_session::uac::ServerStream::ClipboardSync(mut stream)) =
                    anyremote_session::uac::ServerStream::accept(&client_conn).await
                    && let Ok(StreamOpen::FetchFormat {
                        generation: 9,
                        format: ClipboardFormat::Image,
                    }) = stream.read_open().await
                {
                    write_message(
                        stream.send_mut(),
                        &FetchReply::Ok {
                            size: large_png.len() as u64,
                        },
                    )
                    .await
                    .unwrap();
                    let mut off = 0;
                    while off < large_png.len() {
                        let end = (off + CHUNK_BYTES).min(large_png.len());
                        stream
                            .send_mut()
                            .write_all(&large_png[off..end])
                            .await
                            .unwrap();
                        off = end;
                    }
                    stream.send_mut().finish().unwrap();
                    stream.complete();
                }
            });

            let host_fetcher = QuicRemoteFetcher {
                connection: server_link.connection.clone(),
                runtime: tokio::runtime::Handle::current(),
                allowed: Arc::new(AtomicBool::new(true)),
            };
            let fetched = tokio::task::spawn_blocking(move || {
                host_fetcher.fetch_format(9, ClipboardFormat::Image)
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(fetched, expected_png);

            let _ = client_serve_task.await;
            client_offer_task.abort();
            host_accept_task.abort();
            server_link.connection.close(0u32.into(), b"test done");
            client_link.connection.close(0u32.into(), b"test done");
            server.close();
        });
    }
}
