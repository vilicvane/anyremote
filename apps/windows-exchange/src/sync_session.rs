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
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};
use tokio::{io::AsyncReadExt, sync::mpsc, task::JoinHandle};

const FORMAT_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const FILE_OPEN_TIMEOUT: Duration = Duration::from_secs(12);
const FILE_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

struct LocalOfferTable {
    generation: u64,
    file_paths: Vec<Option<PathBuf>>,
}

struct Shared {
    connection: Connection,
    allowed: AtomicBool,
    backend: Arc<ClipboardSyncBackend>,
    local_files: Mutex<Option<LocalOfferTable>>,
    outbound_offers: Mutex<Option<mpsc::Sender<OfferMessage>>>,
}

impl Shared {
    fn is_allowed(&self) -> bool {
        self.allowed.load(Ordering::Acquire) && self.connection.close_reason().is_none()
    }

    fn send_offer_message(&self, msg: OfferMessage) {
        let sender = self
            .outbound_offers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(tx) = sender {
            let _ = tx.try_send(msg);
        }
    }
}

struct QuicRemoteFetcher {
    connection: Connection,
    runtime: tokio::runtime::Handle,
    allowed: Arc<AtomicBool>,
}

struct QuicByteStream {
    rx: std_mpsc::Receiver<Result<Option<Vec<u8>>>>,
    task: Option<JoinHandle<()>>,
    finished: bool,
}

impl RemoteByteStream for QuicByteStream {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        match self.rx.recv_timeout(FILE_CHUNK_TIMEOUT) {
            Ok(Ok(Some(chunk))) => Ok(Some(chunk)),
            Ok(Ok(None)) => {
                self.finished = true;
                Ok(None)
            }
            Ok(Err(err)) => {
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
        self.runtime.block_on(async move {
            tokio::time::timeout(FORMAT_FETCH_TIMEOUT, async {
                let mut stream =
                    Stream::open(&conn, &StreamOpen::FetchFormat { generation, format }).await?;
                stream.send_mut().finish()?;
                let reply: FetchReply = read_message(stream.recv_mut()).await?;
                let FetchReply::Ok { size } = reply else {
                    bail!("peer declined or expired clipboard format");
                };
                ensure!(
                    size > 0 && size <= format.max_bytes(),
                    "fetched clipboard format size out of bounds"
                );
                let mut buf = vec![0u8; size as usize];
                stream.recv_mut().read_exact(&mut buf).await?;
                ensure!(
                    stream.recv_mut().read(&mut [0u8; 1]).await?.is_none(),
                    "trailing bytes in clipboard format reply"
                );
                stream.complete();
                Ok(buf)
            })
            .await
            .context("clipboard format fetch timed out")?
        })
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

        let (tx, rx) = std_mpsc::sync_channel::<Result<Option<Vec<u8>>>>(8);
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
                        if tx.send(Ok(Some(buf))).is_err() {
                            // Consumer dropped IStream -> drop resets QUIC stream immediately!
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        let _ = tx.send(Err(err.into()));
                        return;
                    }
                    Err(_) => {
                        let _ = tx.send(Err(anyhow::anyhow!("virtual file chunk read timed out")));
                        return;
                    }
                }
            }
            stream.complete();
            let _ = tx.send(Ok(None));
        });

        Ok(Box::new(QuicByteStream {
            rx,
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
        let shared = Arc::downgrade(&session.shared);
        let offer_task = tokio::spawn(async move {
            let Ok(stream) = Stream::open(&connection, &StreamOpen::Offers).await else {
                return;
            };
            let Some(shared) = shared.upgrade() else {
                return;
            };
            run_offers_channel(shared, stream).await;
        });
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

        let shared = Arc::new(Shared {
            connection,
            allowed: AtomicBool::new(initial_allowed),
            backend: Arc::clone(&backend),
            local_files: Mutex::new(None),
            outbound_offers: Mutex::new(None),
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
                        if shared.is_allowed() {
                            shared.send_offer_message(OfferMessage::Offer(offer));
                        }
                    }
                    LocalClipboardEvent::Cleared => {
                        *shared.local_files.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        if shared.is_allowed() {
                            shared.send_offer_message(OfferMessage::Clear);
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
            self.shared.send_offer_message(OfferMessage::Clear);
        }
    }

    /// Handles one accepted `ARC1` bidirectional stream (`Offers`,
    /// `FetchFormat`, or `FetchFile`). Safe to call concurrently on spawned tasks.
    pub async fn handle_incoming_stream(&self, mut stream: Stream) -> Result<()> {
        let open = stream.read_open().await?;
        match open {
            StreamOpen::Offers => {
                run_offers_channel(Arc::clone(&self.shared), stream).await;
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

async fn run_offers_channel(shared: Arc<Shared>, stream: Stream) {
    let (mut send, mut recv) = stream.into_parts();
    let (tx, mut rx) = mpsc::channel::<OfferMessage>(32);
    *shared
        .outbound_offers
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx);

    let writer = async {
        while let Some(msg) = rx.recv().await {
            if tokio::time::timeout(Duration::from_secs(10), write_message(&mut send, &msg))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = send.finish();
    };

    let reader = async {
        while let Ok(msg) = read_message::<_, OfferMessage>(&mut recv).await {
            if msg.validate().is_err() {
                break;
            }
            if !shared.is_allowed() {
                continue;
            }
            match msg {
                OfferMessage::Offer(offer) => shared.backend.apply_remote_offer(offer),
                OfferMessage::Clear => shared.backend.clear_remote(),
            }
        }
    };

    tokio::select! {
        _ = writer => {}
        _ = reader => {}
    }

    shared
        .outbound_offers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    shared.backend.clear_remote();
}

async fn serve_fetch_format(
    shared: &Arc<Shared>,
    mut stream: Stream,
    generation: u64,
    format: ClipboardFormat,
) -> Result<()> {
    if !shared.is_allowed() {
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
            write_message(
                stream.send_mut(),
                &FetchReply::Ok {
                    size: bytes.len() as u64,
                },
            )
            .await?;
            tokio::time::timeout(FORMAT_FETCH_TIMEOUT, stream.send_mut().write_all(&bytes))
                .await
                .context("clipboard format send timed out")??;
            stream.send_mut().finish()?;
            stream.complete();
        }
        _ => {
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
    use std::fs;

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
        let shut_down = Arc::new(AtomicBool::new(false));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_ev_tx, mut ev_rx) = mpsc::channel::<LocalClipboardEvent>(8);
        rt.block_on(async {
            let backend = Arc::new(ClipboardSyncBackend::Noop(Arc::clone(&shut_down)));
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
        assert!(shut_down.load(Ordering::Acquire));
        let started = std::time::Instant::now();
        rt.shutdown_timeout(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "runtime shutdown stalled after dropping clipboard sync session"
        );
    }
}
