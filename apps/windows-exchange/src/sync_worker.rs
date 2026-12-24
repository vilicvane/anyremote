//! Medium-integrity persistent clipboard-sync child worker for UIAccess hosts.
//!
//! When `anyremote-windows-host.exe` runs with `TokenUIAccess = 1` (`0x3010`),
//! Win32 UIPI blocks medium-integrity (`0x2000`) desktop apps from sending
//! `WM_RENDERFORMAT` or COM `IDataObject`/`IStream` calls to a UIAccess
//! clipboard owner, and blocks direct UIAccess reads of custom registered
//! formats (`>= 0xC000`). Spawning the same binary via `CreateProcessW`
//! (`--clipboard-sync-worker`) inside a kill-on-close JobObject drops
//! `TokenUIAccess` back to medium integrity so all desktop apps seamlessly
//! paste delayed-rendered formats and OLE virtual files.

use crate::{
    sync_native::{LocalClipboardEvent, NativeClipboardSync},
    virtual_files::{RemoteByteStream, RemoteFetcher},
    worker::current_process_has_ui_access,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::clipboard_sync::{ClipboardFormat, ClipboardOffer, MAX_IMAGE_BYTES};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{BufReader, BufWriter, Read, Write},
    mem::size_of,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc as tokio_mpsc;
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{CREATE_NO_WINDOW, WaitForSingleObject},
    },
};

const MAX_IPC_FRAME_BYTES: usize = (MAX_IMAGE_BYTES as usize) + 512 * 1024;
const FORMAT_IPC_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_OPEN_IPC_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_CHUNK_IPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
enum HostToWorker {
    ApplyRemoteOffer(ClipboardOffer),
    ClearRemote,
    ReadLocalFormat {
        req_id: u64,
        generation: u64,
        format: ClipboardFormat,
    },
    FetchFormatReply {
        req_id: u64,
        payload: Option<Vec<u8>>,
    },
    OpenFileReply {
        stream_id: u64,
        ok: bool,
    },
    FileChunk {
        stream_id: u64,
        data: Vec<u8>,
    },
    FileError {
        stream_id: u64,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize)]
enum WorkerToHost {
    LocalOffer {
        offer: ClipboardOffer,
        file_paths: Vec<Option<PathBuf>>,
    },
    LocalCleared,
    ReadLocalFormatReply {
        req_id: u64,
        payload: Option<Vec<u8>>,
    },
    FetchFormat {
        req_id: u64,
        generation: u64,
        format: ClipboardFormat,
    },
    OpenFile {
        stream_id: u64,
        generation: u64,
        index: u32,
        offset: u64,
    },
    CloseFile {
        stream_id: u64,
    },
}

fn write_frame<T: Serialize>(writer: &mut impl Write, msg: &T) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    ensure!(
        body.len() <= MAX_IPC_FRAME_BYTES,
        "clipboard sync IPC frame too large"
    );
    let len = (body.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_frame<T: for<'de> Deserialize<'de>>(reader: &mut impl Read) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    ensure!(
        (1..=MAX_IPC_FRAME_BYTES).contains(&len),
        "invalid clipboard sync IPC frame length {len}"
    );
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

/// Unified clipboard sync backend: runs in-process at medium integrity, or
/// delegates to a persistent medium-integrity same-binary child when the parent
/// holds `TokenUIAccess = 1`.
pub(crate) enum ClipboardSyncBackend {
    InProcess(NativeClipboardSync),
    MediumWorker(MediumWorkerProxy),
    #[cfg(test)]
    Noop(Arc<std::sync::atomic::AtomicBool>),
}

impl ClipboardSyncBackend {
    pub(crate) fn start(
        medium_worker_flag: Option<&'static str>,
        fetcher: Arc<dyn RemoteFetcher>,
        events: tokio_mpsc::Sender<LocalClipboardEvent>,
    ) -> Result<Self> {
        if let Some(flag) = medium_worker_flag
            && current_process_has_ui_access()
        {
            Ok(Self::MediumWorker(MediumWorkerProxy::start(
                flag, fetcher, events,
            )?))
        } else {
            Ok(Self::InProcess(NativeClipboardSync::start(
                fetcher, events,
            )?))
        }
    }

    pub(crate) fn apply_remote_offer(&self, offer: ClipboardOffer) {
        match self {
            Self::InProcess(native) => native.apply_remote_offer(offer),
            Self::MediumWorker(proxy) => proxy.apply_remote_offer(offer),
            #[cfg(test)]
            Self::Noop(_) => {}
        }
    }

    pub(crate) fn clear_remote(&self) {
        match self {
            Self::InProcess(native) => native.clear_remote(),
            Self::MediumWorker(proxy) => proxy.clear_remote(),
            #[cfg(test)]
            Self::Noop(_) => {}
        }
    }

    pub(crate) fn read_local_format(
        &self,
        generation: u64,
        format: ClipboardFormat,
    ) -> Result<Vec<u8>> {
        match self {
            Self::InProcess(native) => native.read_local_format(generation, format),
            Self::MediumWorker(proxy) => proxy.read_local_format(generation, format),
            #[cfg(test)]
            Self::Noop(_) => bail!("noop backend"),
        }
    }

    pub(crate) fn shutdown(&self) {
        match self {
            Self::InProcess(native) => native.shutdown(),
            Self::MediumWorker(proxy) => proxy.shutdown(),
            #[cfg(test)]
            Self::Noop(flag) => flag.store(true, Ordering::Release),
        }
    }
}

type PendingPayloadMap = Arc<Mutex<HashMap<u64, mpsc::SyncSender<Option<Vec<u8>>>>>>;
type StreamChannelMap = Arc<Mutex<HashMap<u64, mpsc::SyncSender<Result<Option<Vec<u8>>>>>>>;

struct MediumWorkerRuntime {
    child: Child,
    _job: OwnedHandle,
    reader_thread: Option<JoinHandle<()>>,
}

/// Parent-side proxy managing the persistent medium-integrity worker process.
pub(crate) struct MediumWorkerProxy {
    stdin: Arc<Mutex<BufWriter<ChildStdin>>>,
    next_req: AtomicU64,
    pending_reads: PendingPayloadMap,
    active_streams: Arc<Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>>,
    runtime: Mutex<Option<MediumWorkerRuntime>>,
}

impl MediumWorkerProxy {
    fn start(
        flag: &str,
        fetcher: Arc<dyn RemoteFetcher>,
        events: tokio_mpsc::Sender<LocalClipboardEvent>,
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("locate clipboard sync worker executable")?;
        // SAFETY: creates a private kill-on-close JobObject owned by `_job`.
        let raw_job = unsafe { CreateJobObjectW(None, None) }?;
        // SAFETY: transfers ownership of the new JobObject handle once.
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job.0) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: sets extended limit flags on owned JobObject.
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
        }

        let mut command = Command::new(exe);
        command
            .arg(flag)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0);
        for name in [
            "SystemRoot",
            "WINDIR",
            "TEMP",
            "TMP",
            "LOCALAPPDATA",
            "APPDATA",
            "USERPROFILE",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command
            .spawn()
            .context("spawn medium clipboard sync worker")?;
        // SAFETY: assigns newly spawned child process to kill-on-close JobObject.
        if let Err(err) = unsafe {
            AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle()))
        } {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err.into());
        }

        let stdin = Arc::new(Mutex::new(BufWriter::new(
            child.stdin.take().context("worker missing stdin")?,
        )));
        let stdout: ChildStdout = child.stdout.take().context("worker missing stdout")?;
        let pending_reads: PendingPayloadMap = Arc::default();
        let active_streams: Arc<Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>> =
            Arc::default();

        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending_reads);
        let reader_streams = Arc::clone(&active_streams);
        let reader_thread = thread::Builder::new()
            .name("clipboard-sync-proxy-io".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(msg)) = read_frame::<WorkerToHost>(&mut reader) {
                    match msg {
                        WorkerToHost::LocalOffer { offer, file_paths } => {
                            let _ =
                                events.try_send(LocalClipboardEvent::Offer { offer, file_paths });
                        }
                        WorkerToHost::LocalCleared => {
                            let _ = events.try_send(LocalClipboardEvent::Cleared);
                        }
                        WorkerToHost::ReadLocalFormatReply { req_id, payload } => {
                            if let Some(tx) = reader_pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&req_id)
                            {
                                let _ = tx.send(payload);
                            }
                        }
                        WorkerToHost::FetchFormat {
                            req_id,
                            generation,
                            format,
                        } => {
                            let fetcher = Arc::clone(&fetcher);
                            let out = Arc::clone(&reader_stdin);
                            thread::spawn(move || {
                                let payload = fetcher.fetch_format(generation, format).ok();
                                let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = write_frame(
                                    &mut *w,
                                    &HostToWorker::FetchFormatReply { req_id, payload },
                                );
                            });
                        }
                        WorkerToHost::OpenFile {
                            stream_id,
                            generation,
                            index,
                            offset,
                        } => {
                            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            reader_streams
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(stream_id, Arc::clone(&cancel));
                            let fetcher = Arc::clone(&fetcher);
                            let out = Arc::clone(&reader_stdin);
                            let streams_map = Arc::clone(&reader_streams);
                            thread::spawn(move || {
                                match fetcher.open_file_stream(generation, index, offset) {
                                    Ok(mut stream) => {
                                        {
                                            let mut w =
                                                out.lock().unwrap_or_else(|e| e.into_inner());
                                            if write_frame(
                                                &mut *w,
                                                &HostToWorker::OpenFileReply {
                                                    stream_id,
                                                    ok: true,
                                                },
                                            )
                                            .is_err()
                                            {
                                                streams_map
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .remove(&stream_id);
                                                return;
                                            }
                                        }
                                        loop {
                                            if cancel.load(Ordering::Acquire) {
                                                break;
                                            }
                                            match stream.next_chunk() {
                                                Ok(Some(data)) => {
                                                    let mut w = out
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if write_frame(
                                                        &mut *w,
                                                        &HostToWorker::FileChunk {
                                                            stream_id,
                                                            data,
                                                        },
                                                    )
                                                    .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                Ok(None) => {
                                                    let mut w = out
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    let _ = write_frame(
                                                        &mut *w,
                                                        &HostToWorker::FileChunk {
                                                            stream_id,
                                                            data: Vec::new(),
                                                        },
                                                    );
                                                    break;
                                                }
                                                Err(_) => {
                                                    let mut w = out
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    let _ = write_frame(
                                                        &mut *w,
                                                        &HostToWorker::FileError { stream_id },
                                                    );
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
                                        let _ = write_frame(
                                            &mut *w,
                                            &HostToWorker::OpenFileReply {
                                                stream_id,
                                                ok: false,
                                            },
                                        );
                                    }
                                }
                                streams_map
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&stream_id);
                            });
                        }
                        WorkerToHost::CloseFile { stream_id } => {
                            if let Some(cancel) = reader_streams
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&stream_id)
                            {
                                cancel.store(true, Ordering::Release);
                            }
                        }
                    }
                }
                // Unblock any pending local reads on worker exit.
                reader_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            })
            .context("spawn clipboard sync proxy I/O thread")?;

        Ok(Self {
            stdin,
            next_req: AtomicU64::new(1),
            pending_reads,
            active_streams,
            runtime: Mutex::new(Some(MediumWorkerRuntime {
                child,
                _job: job,
                reader_thread: Some(reader_thread),
            })),
        })
    }

    fn shutdown(&self) {
        let Some(mut rt) = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        for cancel in self
            .active_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            cancel.store(true, Ordering::Release);
        }
        self.send(&HostToWorker::Shutdown);
        // Give the medium-integrity worker a brief bounded window to clear any
        // owned remote clipboard placeholder before force-terminating it.
        // SAFETY: waits at most 300ms on owned child process handle.
        unsafe {
            let _ = WaitForSingleObject(HANDLE(rt.child.as_raw_handle()), 300);
        }
        if rt.child.try_wait().ok().flatten().is_none() {
            let _ = rt.child.kill();
        }
        let _ = rt.child.wait();
        if let Some(t) = rt.reader_thread.take() {
            let _ = t.join();
        }
    }

    fn send(&self, msg: &HostToWorker) {
        let mut w = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let _ = write_frame(&mut *w, msg);
    }

    fn apply_remote_offer(&self, offer: ClipboardOffer) {
        self.send(&HostToWorker::ApplyRemoteOffer(offer));
    }

    fn clear_remote(&self) {
        self.send(&HostToWorker::ClearRemote);
    }

    fn read_local_format(&self, generation: u64, format: ClipboardFormat) -> Result<Vec<u8>> {
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, tx);
        self.send(&HostToWorker::ReadLocalFormat {
            req_id,
            generation,
            format,
        });
        let result = rx
            .recv_timeout(FORMAT_IPC_TIMEOUT)
            .ok()
            .flatten()
            .context("medium clipboard sync worker returned no format payload");
        self.pending_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req_id);
        result
    }
}

impl Drop for MediumWorkerProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Child-side `RemoteFetcher` forwarding `WM_RENDERFORMAT` and `IStream::Read`
/// requests back over stdout/stdin to the parent UIAccess host.
struct WorkerSideFetcher {
    stdout: Arc<Mutex<BufWriter<std::io::Stdout>>>,
    next_id: AtomicU64,
    pending_formats: PendingPayloadMap,
    pending_opens: Arc<Mutex<HashMap<u64, mpsc::SyncSender<bool>>>>,
    stream_channels: StreamChannelMap,
}

impl WorkerSideFetcher {
    fn send(&self, msg: &WorkerToHost) -> Result<()> {
        let mut w = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut *w, msg)
    }
}

struct IpcByteStream {
    stream_id: u64,
    rx: mpsc::Receiver<Result<Option<Vec<u8>>>>,
    stdout: Arc<Mutex<BufWriter<std::io::Stdout>>>,
    channels: StreamChannelMap,
    finished: bool,
}

impl RemoteByteStream for IpcByteStream {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        match self.rx.recv_timeout(FILE_CHUNK_IPC_TIMEOUT) {
            Ok(Ok(Some(data))) => Ok(Some(data)),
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
                bail!("clipboard sync file chunk timed out")
            }
        }
    }
}

impl Drop for IpcByteStream {
    fn drop(&mut self) {
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.stream_id);
        if !self.finished {
            let mut w = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write_frame(
                &mut *w,
                &WorkerToHost::CloseFile {
                    stream_id: self.stream_id,
                },
            );
        }
    }
}

impl RemoteFetcher for WorkerSideFetcher {
    fn fetch_format(&self, generation: u64, format: ClipboardFormat) -> Result<Vec<u8>> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_formats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, tx);
        if let Err(err) = self.send(&WorkerToHost::FetchFormat {
            req_id,
            generation,
            format,
        }) {
            self.pending_formats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req_id);
            return Err(err);
        }
        let result = rx
            .recv_timeout(FORMAT_IPC_TIMEOUT)
            .ok()
            .flatten()
            .context("remote clipboard format unavailable");
        self.pending_formats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req_id);
        result
    }

    fn open_file_stream(
        &self,
        generation: u64,
        index: u32,
        offset: u64,
    ) -> Result<Box<dyn RemoteByteStream>> {
        let stream_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (open_tx, open_rx) = mpsc::sync_channel(1);
        let (chunk_tx, chunk_rx) = mpsc::sync_channel(8);
        self.pending_opens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stream_id, open_tx);
        self.stream_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stream_id, chunk_tx);
        if let Err(err) = self.send(&WorkerToHost::OpenFile {
            stream_id,
            generation,
            index,
            offset,
        }) {
            self.pending_opens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&stream_id);
            self.stream_channels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&stream_id);
            return Err(err);
        }
        let ok = open_rx.recv_timeout(FILE_OPEN_IPC_TIMEOUT).unwrap_or(false);
        self.pending_opens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
        if !ok {
            self.stream_channels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&stream_id);
            bail!("remote virtual file stream unavailable");
        }
        Ok(Box::new(IpcByteStream {
            stream_id,
            rx: chunk_rx,
            stdout: Arc::clone(&self.stdout),
            channels: Arc::clone(&self.stream_channels),
            finished: false,
        }))
    }
}

/// Entrypoint for `--clipboard-sync-worker`. Runs at medium integrity
/// (`TokenUIAccess == 0`) hosting the STA clipboard listener, delayed rendering,
/// and OLE virtual-file `IDataObject` for the parent UIAccess host.
pub fn run_clipboard_sync_worker() -> Result<()> {
    ensure!(
        !current_process_has_ui_access(),
        "clipboard sync worker must run without TokenUIAccess"
    );

    let stdout = Arc::new(Mutex::new(BufWriter::new(std::io::stdout())));
    let fetcher = Arc::new(WorkerSideFetcher {
        stdout: Arc::clone(&stdout),
        next_id: AtomicU64::new(1),
        pending_formats: Arc::default(),
        pending_opens: Arc::default(),
        stream_channels: Arc::default(),
    });

    let (ev_tx, mut ev_rx) = tokio_mpsc::channel::<LocalClipboardEvent>(32);
    let native = NativeClipboardSync::start(Arc::clone(&fetcher) as Arc<dyn RemoteFetcher>, ev_tx)?;

    let ev_stdout = Arc::clone(&stdout);
    let ev_thread = thread::Builder::new()
        .name("clipboard-sync-worker-events".into())
        .spawn(move || {
            while let Some(ev) = ev_rx.blocking_recv() {
                let msg = match ev {
                    LocalClipboardEvent::Offer { offer, file_paths } => {
                        WorkerToHost::LocalOffer { offer, file_paths }
                    }
                    LocalClipboardEvent::Cleared => WorkerToHost::LocalCleared,
                };
                let mut w = ev_stdout.lock().unwrap_or_else(|e| e.into_inner());
                if write_frame(&mut *w, &msg).is_err() {
                    break;
                }
            }
        })?;

    let mut stdin = BufReader::new(std::io::stdin());
    while let Ok(Some(cmd)) = read_frame::<HostToWorker>(&mut stdin) {
        match cmd {
            HostToWorker::ApplyRemoteOffer(offer) => native.apply_remote_offer(offer),
            HostToWorker::ClearRemote => native.clear_remote(),
            HostToWorker::ReadLocalFormat {
                req_id,
                generation,
                format,
            } => {
                let payload = native.read_local_format(generation, format).ok();
                let mut w = stdout.lock().unwrap_or_else(|e| e.into_inner());
                if write_frame(
                    &mut *w,
                    &WorkerToHost::ReadLocalFormatReply { req_id, payload },
                )
                .is_err()
                {
                    break;
                }
            }
            HostToWorker::FetchFormatReply { req_id, payload } => {
                if let Some(tx) = fetcher
                    .pending_formats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req_id)
                {
                    let _ = tx.send(payload);
                }
            }
            HostToWorker::OpenFileReply { stream_id, ok } => {
                if let Some(tx) = fetcher
                    .pending_opens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&stream_id)
                {
                    let _ = tx.send(ok);
                }
            }
            HostToWorker::FileChunk { stream_id, data } => {
                let tx = fetcher
                    .stream_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&stream_id)
                    .cloned();
                if let Some(tx) = tx {
                    let item = if data.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(data))
                    };
                    let _ = tx.send(item);
                }
            }
            HostToWorker::FileError { stream_id } => {
                if let Some(tx) = fetcher
                    .stream_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&stream_id)
                {
                    let _ = tx.send(Err(anyhow::anyhow!("remote file stream failed")));
                }
            }
            HostToWorker::Shutdown => break,
        }
    }

    drop(native);
    let _ = ev_thread.join();
    Ok(())
}
