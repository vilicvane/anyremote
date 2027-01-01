use crate::{
    clipboard::{self, Content, Received},
    files::{self, SourceBatch, Staged},
    image_codec::{self, ClipboardImage},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    chunk_compress::{ChunkCompressor, ChunkDecompressor, read_chunk_frame},
    exchange::{CHUNK, Connection, Direction, Manifest, Request, Status, Stream},
    read_message, write_message,
};
use sha2::{Digest, Sha256};
use std::{
    io::{Read as _, Write as _},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, mpsc, watch},
};
#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
async fn progress<T, E: Into<anyhow::Error>>(
    future: impl Future<Output = Result<T, E>>,
) -> Result<T> {
    tokio::time::timeout(IO_TIMEOUT, future)
        .await
        .context("clipboard exchange stopped making progress")?
        .map_err(Into::into)
}

pub enum Action {
    PushClipboard,
    PullClipboard,
    SendFiles(Vec<PathBuf>),
    DropFiles {
        paths: Vec<PathBuf>,
        client_point: Option<[i32; 2]>,
    },
}

/// Shared by the network operation and the owning attachment actor. Cancellation
/// races with publication at a single explicit point, immediately before the
/// recipient changes its clipboard. Already committed copies cannot be undone.
#[derive(Clone)]
pub struct Scope {
    state: Arc<AtomicU8>,
    signal: watch::Sender<bool>,
}
impl Default for Scope {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(0)),
            signal: watch::channel(false).0,
        }
    }
}
impl Scope {
    pub fn cancel(&self) {
        if self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.signal.send_replace(true);
        }
    }
    /// Retire network work even when the payload's final commit was already
    /// sent. The recipient's completed clipboard publication is irreversible.
    pub fn revoke(&self) {
        self.state.store(1, Ordering::Release);
        self.signal.send_replace(true);
    }
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.state.load(Ordering::Acquire) == 0,
            "exchange permission expired"
        );
        Ok(())
    }
    pub(crate) fn begin_publication(&self) -> Result<()> {
        self.state
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| anyhow::anyhow!("exchange cancelled before publication"))?;
        Ok(())
    }
    async fn cancelled(&self) {
        let mut signal = self.signal.subscribe();
        let _ = signal.wait_for(|cancelled| *cancelled).await;
    }
    async fn run<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        struct Guard<'a>(&'a Scope);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.revoke();
            }
        }
        let _guard = Guard(self);
        tokio::select! {biased;
            _=self.cancelled()=>anyhow::bail!("clipboard exchange cancelled"),
            result=tokio::time::timeout(Duration::from_secs(600),operation)=>result.context("clipboard exchange deadline expired")?,
        }
    }
}

#[derive(Clone)]
pub struct Exchange {
    retained: Arc<Mutex<Option<tempfile::TempDir>>>,
    native: Arc<Semaphore>,
    medium_worker_flag: Option<&'static str>,
}
impl Default for Exchange {
    fn default() -> Self {
        Self {
            retained: Arc::default(),
            native: Arc::new(Semaphore::new(1)),
            medium_worker_flag: None,
        }
    }
}
impl Exchange {
    pub fn with_medium_worker(flag: &'static str) -> Self {
        let use_worker = crate::worker::current_process_has_ui_access();
        Self {
            retained: Arc::default(),
            native: Arc::new(Semaphore::new(1)),
            medium_worker_flag: use_worker.then_some(flag),
        }
    }
    async fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let slot = self
            .native
            .clone()
            .try_acquire_owned()
            .context("previous clipboard operation still running")?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            job()
        })
        .await?
    }
    async fn source(&self, paths: Option<Vec<PathBuf>>, scope: &Scope) -> Result<Source> {
        let scope = scope.clone();
        let worker_flag = self.medium_worker_flag;
        self.blocking(move || {
            scope.check()?;
            let content = match (paths, worker_flag) {
                (Some(files), _) => Content::Files(files),
                (None, Some(flag)) => crate::worker::read(flag, &scope)?,
                (None, None) => clipboard::read(&scope)?,
            };
            let source = match content {
                Content::Text(s) => Source::Text(s),
                Content::Image(image) => Source::Image(image),
                Content::Files(paths) => Source::Files(files::sources(paths)?),
            };
            scope.check()?;
            Ok(source)
        })
        .await
    }
    async fn publish(&self, received: Received, scope: &Scope) -> Result<Option<Vec<PathBuf>>> {
        let scope = scope.clone();
        let retained = self.retained.clone();
        let worker_flag = self.medium_worker_flag;
        self.blocking(move || {
            match worker_flag {
                Some(flag) => crate::worker::publish(flag, &received, &scope)?,
                None => clipboard::publish(&received, &scope)?,
            }
            let mut guard = retained
                .lock()
                .map_err(|_| anyhow::anyhow!("clipboard storage unavailable"))?;
            match received {
                Received::Files(batch) => {
                    let paths = batch.paths;
                    *guard = Some(batch.directory);
                    Ok(Some(paths))
                }
                Received::Text(_) | Received::Image(_) => {
                    *guard = None;
                    Ok(None)
                }
            }
        })
        .await
    }
}

enum Source {
    Text(String),
    Image(ClipboardImage),
    Files(SourceBatch),
}
async fn send_body(
    writer: &mut (impl AsyncWrite + Unpin),
    reader: &mut (impl AsyncRead + Unpin),
    size: u64,
) -> Result<()> {
    let mut digest = Sha256::new();
    let mut bytes = vec![0; CHUNK];
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        progress(reader.read_exact(&mut bytes[..count])).await?;
        digest.update(&bytes[..count]);
        progress(writer.write_all(&bytes[..count])).await?;
        remaining -= count as u64;
    }
    ensure!(
        reader.read(&mut bytes[..1]).await? == 0,
        "source file grew during transfer"
    );
    progress(writer.write_all(&digest.finalize())).await?;
    Ok(())
}

async fn receive_body(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    size: u64,
) -> Result<()> {
    let mut digest = Sha256::new();
    let mut bytes = vec![0; CHUNK];
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        progress(reader.read_exact(&mut bytes[..count])).await?;
        digest.update(&bytes[..count]);
        progress(writer.write_all(&bytes[..count])).await?;
        remaining -= count as u64;
    }
    let mut expected = [0u8; 32];
    progress(reader.read_exact(&mut expected)).await?;
    ensure!(
        digest.finalize()[..] == expected,
        "clipboard content checksum mismatch"
    );
    writer.flush().await?;
    Ok(())
}

async fn send_file_body_compressed(
    writer: &mut (impl AsyncWrite + Unpin),
    std_file: std::fs::File,
    size: u64,
) -> Result<()> {
    enum Msg {
        Frame(Vec<u8>),
        Digest([u8; 32]),
    }
    let (tx, mut rx) = mpsc::channel::<Result<Msg>>(4);
    let producer = tokio::task::spawn_blocking(move || {
        let mut file = std_file;
        let mut digest = Sha256::new();
        let mut raw_buf = vec![0u8; CHUNK];
        let mut compressor = ChunkCompressor::new();
        let mut remaining = size;
        while remaining > 0 {
            let count = remaining.min(CHUNK as u64) as usize;
            if let Err(err) = file.read_exact(&mut raw_buf[..count]) {
                let _ = tx.blocking_send(Err(err.into()));
                return;
            }
            digest.update(&raw_buf[..count]);
            match compressor.encode_frame(&raw_buf[..count]) {
                Ok(frame) => {
                    if tx.blocking_send(Ok(Msg::Frame(frame))).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.blocking_send(Err(err));
                    return;
                }
            }
            remaining -= count as u64;
        }
        let mut extra = [0u8; 1];
        match file.read(&mut extra) {
            Ok(0) => {
                let hash: [u8; 32] = digest.finalize().into();
                let _ = tx.blocking_send(Ok(Msg::Digest(hash)));
            }
            Ok(_) => {
                let _ = tx.blocking_send(Err(anyhow::anyhow!("source file grew during transfer")));
            }
            Err(err) => {
                let _ = tx.blocking_send(Err(err.into()));
            }
        }
    });

    let mut sent_digest = false;
    while let Some(msg) = rx.recv().await {
        match msg? {
            Msg::Frame(frame) => progress(writer.write_all(&frame)).await?,
            Msg::Digest(hash) => {
                progress(writer.write_all(&hash)).await?;
                sent_digest = true;
            }
        }
    }
    let _ = producer.await;
    ensure!(
        sent_digest,
        "compressed file producer exited without digest"
    );
    Ok(())
}

async fn receive_file_body_compressed(
    reader: &mut (impl AsyncRead + Unpin),
    std_file: std::fs::File,
    size: u64,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<(u8, usize, Vec<u8>)>(4);
    let consumer = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
        let mut file = std_file;
        let mut digest = Sha256::new();
        let mut decompressor = ChunkDecompressor::new();
        while let Some((encoding, expected_raw_len, payload)) = rx.blocking_recv() {
            let raw = decompressor.decode_frame(encoding, &payload, expected_raw_len)?;
            digest.update(&raw);
            file.write_all(&raw)?;
        }
        file.flush()?;
        Ok(digest.finalize().into())
    });

    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        let (encoding, payload) = progress(read_chunk_frame(reader, count)).await?;
        if tx.send((encoding, count, payload)).await.is_err() {
            break;
        }
        remaining -= count as u64;
    }
    drop(tx);
    let actual_digest = consumer.await??;
    ensure!(remaining == 0, "compressed file transfer aborted early");
    let mut expected = [0u8; 32];
    progress(reader.read_exact(&mut expected)).await?;
    ensure!(
        actual_digest == expected,
        "clipboard content checksum mismatch"
    );
    Ok(())
}

async fn send(
    stream: &mut Stream,
    source: Source,
    scope: &Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    let compressed = stream.is_compressed();
    match source {
        Source::Text(text) => {
            let size = text.len() as u64;
            write_message(&mut stream.send, &Manifest::Text { size }).await?;
            if compressed {
                let (wire, digest) =
                    tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, [u8; 32])> {
                        let raw = text.as_bytes();
                        let digest: [u8; 32] = Sha256::digest(raw).into();
                        let wire = ChunkCompressor::new().encode_all(raw)?;
                        Ok((wire, digest))
                    })
                    .await??;
                let mut offset = 0usize;
                while offset < wire.len() {
                    let end = (offset + CHUNK).min(wire.len());
                    progress(stream.send.write_all(&wire[offset..end])).await?;
                    offset = end;
                }
                progress(stream.send.write_all(&digest)).await?;
            } else {
                send_body(&mut stream.send, &mut text.as_bytes(), size).await?;
            }
        }
        Source::Image(image) => {
            let size = image.png.len() as u64;
            write_message(
                &mut stream.send,
                &Manifest::Image {
                    width: image.width,
                    height: image.height,
                    size,
                },
            )
            .await?;
            send_body(&mut stream.send, &mut image.png.as_slice(), size).await?;
        }
        Source::Files(batch) => {
            let manifest = Manifest::Files {
                directories: batch.directories,
                files: batch.files.iter().map(|f| f.item.clone()).collect(),
            };
            write_message(&mut stream.send, &manifest).await?;
            for file in batch.files {
                if compressed {
                    send_file_body_compressed(&mut stream.send, file.file, file.item.size).await?;
                } else {
                    send_body(
                        &mut stream.send,
                        &mut tokio::fs::File::from_std(file.file),
                        file.item.size,
                    )
                    .await?;
                }
            }
        }
    }
    // The receiver accepts only a clean FIN after the complete body. Cancel
    // before this boundary resets the stream; afterwards wait for its ACK.
    verify().await?;
    scope.begin_publication()?;
    stream.send.finish()?;
    Ok(())
}

async fn receive(stream: &mut Stream) -> Result<Received> {
    let compressed = stream.is_compressed();
    let manifest: Manifest = progress(read_message(&mut stream.recv)).await?;
    manifest.validate()?;
    let received = match manifest {
        Manifest::Text { size } => {
            let bytes = if compressed {
                let total = size as usize;
                let mut frames = Vec::with_capacity(total.div_ceil(CHUNK));
                let mut remaining = total;
                while remaining > 0 {
                    let count = remaining.min(CHUNK);
                    let (encoding, payload) =
                        progress(read_chunk_frame(&mut stream.recv, count)).await?;
                    frames.push((encoding, count, payload));
                    remaining -= count;
                }
                let mut expected = [0u8; 32];
                progress(stream.recv.read_exact(&mut expected)).await?;
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let mut decompressor = ChunkDecompressor::new();
                    let mut out = Vec::with_capacity(total);
                    for (encoding, count, payload) in frames {
                        out.extend_from_slice(
                            &decompressor.decode_frame(encoding, &payload, count)?,
                        );
                    }
                    ensure!(
                        Sha256::digest(&out)[..] == expected,
                        "clipboard content checksum mismatch"
                    );
                    Ok(out)
                })
                .await??
            } else {
                let mut bytes = Vec::with_capacity(size as usize);
                receive_body(&mut stream.recv, &mut bytes, size).await?;
                bytes
            };
            let text = String::from_utf8(bytes)?;
            ensure!(
                !text.contains('\0'),
                "invalid embedded NUL in clipboard text"
            );
            Received::Text(text)
        }
        Manifest::Image {
            width,
            height,
            size,
        } => {
            let mut bytes = Vec::with_capacity(size as usize);
            receive_body(&mut stream.recv, &mut bytes, size).await?;
            let image =
                tokio::task::spawn_blocking(move || image_codec::decode_png(&bytes)).await??;
            ensure!(
                image.width == width && image.height == height,
                "clipboard PNG dimensions differ from manifest"
            );
            Received::Image(image)
        }
        Manifest::Files { directories, files } => {
            let mut batch = tokio::task::spawn_blocking(move || -> Result<_> {
                let mut batch = Staged::new()?;
                for dir in &directories {
                    batch.create_dir(dir)?;
                }
                Ok(batch)
            })
            .await??;
            for item in files {
                let (next, file) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let file = batch.create(&item.name)?;
                    Ok((batch, file))
                })
                .await??;
                batch = next;
                if compressed {
                    receive_file_body_compressed(&mut stream.recv, file, item.size).await?;
                } else {
                    receive_body(
                        &mut stream.recv,
                        &mut tokio::fs::File::from_std(file),
                        item.size,
                    )
                    .await?;
                }
            }
            Received::Files(batch)
        }
    };
    progress(stream.end()).await?;
    Ok(received)
}

async fn expect(stream: &mut Stream, want: Status) -> Result<()> {
    let status: Status = progress(read_message(&mut stream.recv)).await?;
    ensure!(
        status == want,
        "peer declined or could not complete clipboard exchange"
    );
    Ok(())
}
async fn ack(stream: &mut Stream, status: Status) -> Result<()> {
    write_message(&mut stream.send, &status).await?;
    stream.send.finish()?;
    Ok(())
}

pub async fn client(
    connection: Connection,
    exchange: Exchange,
    scope: Scope,
    attachment: u64,
    operation: u64,
    action: Action,
) -> Result<()> {
    client_with_compression(
        connection, exchange, scope, attachment, operation, action, false,
    )
    .await
}

pub async fn client_with_compression(
    connection: Connection,
    exchange: Exchange,
    scope: Scope,
    attachment: u64,
    operation: u64,
    action: Action,
    compressed: bool,
) -> Result<()> {
    scope
        .run(async {
            let direction = if matches!(action, Action::PullClipboard) {
                Direction::Pull
            } else {
                Direction::Push
            };
            let drop_client_point = match &action {
                Action::DropFiles { client_point, .. } => *client_point,
                _ => None,
            };
            let mut stream = Stream::open_with_compression(
                &connection,
                Request {
                    attachment,
                    operation,
                    direction,
                    drop_client_point,
                },
                compressed,
            )
            .await?;
            expect(&mut stream, Status::Ready).await?;
            match action {
                Action::PullClipboard => {
                    let data = receive(&mut stream).await?;
                    exchange.publish(data, &scope).await?;
                    ack(&mut stream, Status::Done).await?;
                }
                action => {
                    let paths = match action {
                        Action::SendFiles(paths) | Action::DropFiles { paths, .. } => Some(paths),
                        Action::PushClipboard | Action::PullClipboard => None,
                    };
                    let source = exchange.source(paths, &scope).await?;
                    send(&mut stream, source, &scope, async || Ok(())).await?;
                    expect(&mut stream, Status::Done).await?;
                    stream.end().await?;
                }
            }
            stream.complete();
            Ok(())
        })
        .await
}

pub async fn server(
    stream: Stream,
    direction: Direction,
    exchange: Exchange,
    scope: Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    server_with_drop(stream, direction, exchange, scope, verify, async |_| {}).await
}

pub async fn server_with_drop(
    mut stream: Stream,
    direction: Direction,
    exchange: Exchange,
    scope: Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
    on_files_published: impl AsyncFnOnce(Vec<PathBuf>),
) -> Result<()> {
    scope
        .run(async {
            write_message(&mut stream.send, &Status::Ready).await?;
            match direction {
                Direction::Push => {
                    let data = receive(&mut stream).await?;
                    verify().await?;
                    let published_files = exchange.publish(data, &scope).await?;
                    if let Some(paths) = published_files {
                        on_files_published(paths).await;
                    }
                    ack(&mut stream, Status::Done).await?;
                }
                Direction::Pull => {
                    let source = exchange.source(None, &scope).await?;
                    send(&mut stream, source, &scope, verify).await?;
                    expect(&mut stream, Status::Done).await?;
                    stream.end().await?;
                }
            }
            stream.complete();
            Ok(())
        })
        .await
}
