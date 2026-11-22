use crate::{
    clipboard::{self, Content, Received},
    files::{self, SourceFile, Staged},
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{
    exchange::{CHUNK, Connection, Direction, Manifest, Request, Status, Stream},
    read_message, write_message,
};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, watch},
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
}
impl Default for Exchange {
    fn default() -> Self {
        Self {
            retained: Arc::default(),
            native: Arc::new(Semaphore::new(1)),
        }
    }
}
impl Exchange {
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
        self.blocking(move || {
            scope.check()?;
            let content = match paths {
                Some(files) => Content::Files(files),
                None => clipboard::read(&scope)?,
            };
            let source = match content {
                Content::Text(s) => Source::Text(s),
                Content::Files(paths) => Source::Files(files::sources(paths)?),
            };
            scope.check()?;
            Ok(source)
        })
        .await
    }
    async fn publish(&self, received: Received, scope: &Scope) -> Result<()> {
        let scope = scope.clone();
        let retained = self.retained.clone();
        self.blocking(move || {
            clipboard::publish(&received, &scope)?;
            *retained
                .lock()
                .map_err(|_| anyhow::anyhow!("clipboard storage unavailable"))? = match received {
                Received::Files(batch) => Some(batch.directory),
                Received::Text(_) => None,
            };
            Ok(())
        })
        .await
    }
}

enum Source {
    Text(String),
    Files(Vec<SourceFile>),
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

async fn send(
    stream: &mut Stream,
    source: Source,
    scope: &Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    match source {
        Source::Text(text) => {
            let size = text.len() as u64;
            write_message(&mut stream.send, &Manifest::Text { size }).await?;
            send_body(&mut stream.send, &mut text.as_bytes(), size).await?;
        }
        Source::Files(files) => {
            let manifest = Manifest::Files {
                files: files.iter().map(|f| f.item.clone()).collect(),
            };
            write_message(&mut stream.send, &manifest).await?;
            for file in files {
                send_body(
                    &mut stream.send,
                    &mut tokio::fs::File::from_std(file.file),
                    file.item.size,
                )
                .await?;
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
    let manifest: Manifest = progress(read_message(&mut stream.recv)).await?;
    manifest.validate()?;
    let received = match manifest {
        Manifest::Text { size } => {
            let mut bytes = Vec::with_capacity(size as usize);
            receive_body(&mut stream.recv, &mut bytes, size).await?;
            let text = String::from_utf8(bytes)?;
            ensure!(
                !text.contains('\0'),
                "invalid embedded NUL in clipboard text"
            );
            Received::Text(text)
        }
        Manifest::Files { files } => {
            let mut batch = tokio::task::spawn_blocking(Staged::new).await??;
            for item in files {
                let (next, file) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let file = batch.create(&item.name)?;
                    Ok((batch, file))
                })
                .await??;
                batch = next;
                receive_body(
                    &mut stream.recv,
                    &mut tokio::fs::File::from_std(file),
                    item.size,
                )
                .await?;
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
    scope
        .run(async {
            let direction = if matches!(action, Action::PullClipboard) {
                Direction::Pull
            } else {
                Direction::Push
            };
            let mut stream = Stream::open(
                &connection,
                Request {
                    attachment,
                    operation,
                    direction,
                },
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
                    let paths = if let Action::SendFiles(paths) = action {
                        Some(paths)
                    } else {
                        None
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
    mut stream: Stream,
    direction: Direction,
    exchange: Exchange,
    scope: Scope,
    verify: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    scope
        .run(async {
            write_message(&mut stream.send, &Status::Ready).await?;
            match direction {
                Direction::Push => {
                    let data = receive(&mut stream).await?;
                    verify().await?;
                    exchange.publish(data, &scope).await?;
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
