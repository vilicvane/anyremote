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
use anyremote_session::clipboard_sync::{
    CHUNK_BYTES, ClipboardFormat, ClipboardOffer, MAX_IMAGE_BYTES,
};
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
        atomic::{AtomicBool, AtomicU64, Ordering},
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

const MAX_IPC_HEADER_BYTES: usize = 512 * 1024;
const MAX_IPC_PAYLOAD_BYTES: usize = MAX_IMAGE_BYTES as usize;
const LOCAL_READ_IPC_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_OPEN_IPC_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_CHUNK_IPC_TIMEOUT: Duration = Duration::from_secs(30);

fn fetch_format_ipc_timeout(format: ClipboardFormat) -> Duration {
    match format {
        ClipboardFormat::Image => Duration::from_secs(125),
        ClipboardFormat::Text | ClipboardFormat::Html | ClipboardFormat::Rtf => {
            Duration::from_secs(25)
        }
    }
}

trait IpcMessage: Serialize + for<'de> Deserialize<'de> {
    fn max_payload_bytes(&self) -> usize;
}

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
        ok: bool,
    },
    OpenFileReply {
        stream_id: u64,
        ok: bool,
    },
    FileChunk {
        stream_id: u64,
        eof: bool,
    },
    FileError {
        stream_id: u64,
    },
    Shutdown,
}

impl IpcMessage for HostToWorker {
    fn max_payload_bytes(&self) -> usize {
        match self {
            Self::FetchFormatReply { ok: true, .. } => MAX_IPC_PAYLOAD_BYTES,
            Self::FileChunk { eof: false, .. } => CHUNK_BYTES,
            _ => 0,
        }
    }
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
        ok: bool,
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
    ReadChunk {
        stream_id: u64,
    },
    CloseFile {
        stream_id: u64,
    },
}

impl IpcMessage for WorkerToHost {
    fn max_payload_bytes(&self) -> usize {
        match self {
            Self::ReadLocalFormatReply { ok: true, .. } => MAX_IPC_PAYLOAD_BYTES,
            _ => 0,
        }
    }
}

#[derive(Debug)]
enum FrameWriteError {
    Validation(anyhow::Error),
    Io(std::io::Error),
}

fn write_frame<T: IpcMessage>(
    writer: &mut impl Write,
    msg: &T,
    payload: &[u8],
) -> std::result::Result<(), FrameWriteError> {
    let header = serde_json::to_vec(msg)
        .map_err(|err| FrameWriteError::Validation(anyhow::Error::from(err)))?;
    if !(1..=MAX_IPC_HEADER_BYTES).contains(&header.len()) {
        return Err(FrameWriteError::Validation(anyhow::anyhow!(
            "clipboard sync IPC header length {} out of bounds",
            header.len()
        )));
    }
    let max_payload = msg.max_payload_bytes();
    if payload.len() > max_payload {
        return Err(FrameWriteError::Validation(anyhow::anyhow!(
            "clipboard sync IPC payload length {} exceeds limit {}",
            payload.len(),
            max_payload
        )));
    }
    let header_len = (header.len() as u32).to_le_bytes();
    let payload_len = (payload.len() as u32).to_le_bytes();
    writer.write_all(&header_len).map_err(FrameWriteError::Io)?;
    writer.write_all(&header).map_err(FrameWriteError::Io)?;
    writer
        .write_all(&payload_len)
        .map_err(FrameWriteError::Io)?;
    if !payload.is_empty() {
        writer.write_all(payload).map_err(FrameWriteError::Io)?;
    }
    writer.flush().map_err(FrameWriteError::Io)?;
    Ok(())
}

fn read_frame<T: IpcMessage>(reader: &mut impl Read) -> Result<Option<(T, Vec<u8>)>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let header_len = u32::from_le_bytes(len_buf) as usize;
    ensure!(
        (1..=MAX_IPC_HEADER_BYTES).contains(&header_len),
        "invalid clipboard sync IPC header length {header_len}"
    );
    let mut header = vec![0u8; header_len];
    reader.read_exact(&mut header)?;
    let msg: T = serde_json::from_slice(&header)?;

    let mut payload_len_buf = [0u8; 4];
    reader.read_exact(&mut payload_len_buf)?;
    let payload_len = u32::from_le_bytes(payload_len_buf) as usize;
    let max_payload = msg.max_payload_bytes();
    ensure!(
        payload_len <= max_payload,
        "invalid clipboard sync IPC payload length {payload_len} (max {max_payload})"
    );
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok(Some((msg, payload)))
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MockBackendState {
    pub(crate) applied_offers: Mutex<Vec<ClipboardOffer>>,
    pub(crate) local_formats: Mutex<HashMap<(u64, ClipboardFormat), Vec<u8>>>,
    pub(crate) clear_count: AtomicU64,
    pub(crate) shut_down: AtomicBool,
}

/// Unified clipboard sync backend: runs in-process at medium integrity, or
/// delegates to a persistent medium-integrity same-binary child when the parent
/// holds `TokenUIAccess = 1`.
pub(crate) enum ClipboardSyncBackend {
    InProcess(NativeClipboardSync),
    MediumWorker(MediumWorkerProxy),
    #[cfg(test)]
    Mock(Arc<MockBackendState>),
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
            Self::Mock(state) => state
                .applied_offers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(offer),
        }
    }

    pub(crate) fn clear_remote(&self) {
        match self {
            Self::InProcess(native) => native.clear_remote(),
            Self::MediumWorker(proxy) => proxy.clear_remote(),
            #[cfg(test)]
            Self::Mock(state) => {
                state.clear_count.fetch_add(1, Ordering::AcqRel);
            }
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
            Self::Mock(state) => state
                .local_formats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(generation, format))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("mock backend missing format")),
        }
    }

    pub(crate) fn shutdown(&self) {
        match self {
            Self::InProcess(native) => native.shutdown(),
            Self::MediumWorker(proxy) => proxy.shutdown(),
            #[cfg(test)]
            Self::Mock(state) => state.shut_down.store(true, Ordering::Release),
        }
    }
}

type PendingPayloadMap = Arc<Mutex<HashMap<u64, mpsc::SyncSender<Option<Vec<u8>>>>>>;
type StreamChannelMap = Arc<Mutex<HashMap<u64, mpsc::SyncSender<Result<Option<Vec<u8>>>>>>>;
type ActiveStreamCommandMap = Arc<Mutex<HashMap<u64, mpsc::Sender<()>>>>;

struct MediumWorkerRuntime {
    _job: OwnedHandle,
    reader_thread: Option<JoinHandle<()>>,
}

/// Parent-side proxy managing the persistent medium-integrity worker process.
pub(crate) struct MediumWorkerProxy {
    stdin: Arc<Mutex<BufWriter<ChildStdin>>>,
    next_req: AtomicU64,
    pending_reads: PendingPayloadMap,
    active_streams: ActiveStreamCommandMap,
    shutting_down: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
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
            .stderr(Stdio::inherit())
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
        let active_streams: ActiveStreamCommandMap = Arc::default();
        let shutting_down = Arc::new(AtomicBool::new(false));
        let child_slot = Arc::new(Mutex::new(Some(child)));

        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending_reads);
        let reader_streams = Arc::clone(&active_streams);
        let reader_shutting_down = Arc::clone(&shutting_down);
        let reader_child = Arc::clone(&child_slot);
        let reader_thread = thread::Builder::new()
            .name("clipboard-sync-proxy-io".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let exit_err = loop {
                    match read_frame::<WorkerToHost>(&mut reader) {
                        Ok(Some((msg, payload))) => match msg {
                            WorkerToHost::LocalOffer { offer, file_paths } => {
                                let _ = events
                                    .try_send(LocalClipboardEvent::Offer { offer, file_paths });
                            }
                            WorkerToHost::LocalCleared => {
                                let _ = events.try_send(LocalClipboardEvent::Cleared);
                            }
                            WorkerToHost::ReadLocalFormatReply { req_id, ok } => {
                                if let Some(tx) = reader_pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&req_id)
                                {
                                    let reply = (ok && !payload.is_empty()).then_some(payload);
                                    let _ = tx.send(reply);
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
                                    let fetched = match fetcher.fetch_format(generation, format) {
                                        Ok(bytes) if !bytes.is_empty() => Some(bytes),
                                        Ok(_) => {
                                            crate::diag!(
                                                "clipboard_sync proxy fetch_format empty gen={generation} fmt={format:?}"
                                            );
                                            None
                                        }
                                        Err(err) => {
                                            crate::diag!(
                                                "clipboard_sync proxy fetch_format failed gen={generation} fmt={format:?}: {err:#}"
                                            );
                                            None
                                        }
                                    };
                                    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(bytes) = fetched {
                                        if let Err(FrameWriteError::Validation(err)) = write_frame(
                                            &mut *w,
                                            &HostToWorker::FetchFormatReply { req_id, ok: true },
                                            &bytes,
                                        ) {
                                            crate::diag!(
                                                "clipboard_sync fetch format reply rejected: {err:#}"
                                            );
                                            let _ = write_frame(
                                                &mut *w,
                                                &HostToWorker::FetchFormatReply {
                                                    req_id,
                                                    ok: false,
                                                },
                                                &[],
                                            );
                                        }
                                    } else {
                                        let _ = write_frame(
                                            &mut *w,
                                            &HostToWorker::FetchFormatReply { req_id, ok: false },
                                            &[],
                                        );
                                    }
                                });
                            }
                            WorkerToHost::OpenFile {
                                stream_id,
                                generation,
                                index,
                                offset,
                            } => {
                                let (cmd_tx, cmd_rx) = mpsc::channel::<()>();
                                reader_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(stream_id, cmd_tx);
                                let fetcher = Arc::clone(&fetcher);
                                let out = Arc::clone(&reader_stdin);
                                let streams_map = Arc::clone(&reader_streams);
                                thread::spawn(move || {
                                    match fetcher.open_file_stream(generation, index, offset) {
                                        Ok(mut stream) => {
                                            let opened = {
                                                let mut w =
                                                    out.lock().unwrap_or_else(|e| e.into_inner());
                                                write_frame(
                                                    &mut *w,
                                                    &HostToWorker::OpenFileReply {
                                                        stream_id,
                                                        ok: true,
                                                    },
                                                    &[],
                                                )
                                                .is_ok()
                                            };
                                            if opened {
                                                while cmd_rx.recv().is_ok() {
                                                    match stream.next_chunk() {
                                                        Ok(Some(data)) => {
                                                            let mut w = out
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            match write_frame(
                                                                &mut *w,
                                                                &HostToWorker::FileChunk {
                                                                    stream_id,
                                                                    eof: false,
                                                                },
                                                                &data,
                                                            ) {
                                                                Ok(()) => {}
                                                                Err(FrameWriteError::Validation(
                                                                    err,
                                                                )) => {
                                                                    crate::diag!(
                                                                        "clipboard_sync file chunk rejected: {err:#}"
                                                                    );
                                                                    let _ = write_frame(
                                                                        &mut *w,
                                                                        &HostToWorker::FileError {
                                                                            stream_id,
                                                                        },
                                                                        &[],
                                                                    );
                                                                    break;
                                                                }
                                                                Err(FrameWriteError::Io(_)) => {
                                                                    break;
                                                                }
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
                                                                    eof: true,
                                                                },
                                                                &[],
                                                            );
                                                            break;
                                                        }
                                                        Err(err) => {
                                                            crate::diag!(
                                                                "clipboard_sync proxy file chunk failed stream={stream_id}: {err:#}"
                                                            );
                                                            let mut w = out
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            let _ = write_frame(
                                                                &mut *w,
                                                                &HostToWorker::FileError {
                                                                    stream_id,
                                                                },
                                                                &[],
                                                            );
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            crate::diag!(
                                                "clipboard_sync proxy open_file failed gen={generation} idx={index}: {err:#}"
                                            );
                                            let mut w =
                                                out.lock().unwrap_or_else(|e| e.into_inner());
                                            let _ = write_frame(
                                                &mut *w,
                                                &HostToWorker::OpenFileReply {
                                                    stream_id,
                                                    ok: false,
                                                },
                                                &[],
                                            );
                                        }
                                    }
                                    streams_map
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&stream_id);
                                });
                            }
                            WorkerToHost::ReadChunk { stream_id } => {
                                let sender = reader_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get(&stream_id)
                                    .cloned();
                                if let Some(tx) = sender {
                                    let _ = tx.send(());
                                }
                            }
                            WorkerToHost::CloseFile { stream_id } => {
                                reader_streams
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&stream_id);
                            }
                        },
                        Ok(None) => break None,
                        Err(err) => break Some(err),
                    }
                };
                // Unblock all pending local reads and parked file-stream threads on worker exit.
                reader_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                reader_streams
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                if !reader_shutting_down.load(Ordering::Acquire) {
                    let status = reader_child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .and_then(|c| {
                            // Give the exiting worker a brief bounded window to
                            // finalize its exit code after closing stdout.
                            // SAFETY: waits at most 500ms on owned child handle.
                            unsafe {
                                let _ = WaitForSingleObject(HANDLE(c.as_raw_handle()), 500);
                            }
                            c.try_wait().ok().flatten()
                        });
                    match exit_err {
                        Some(err) => crate::diag!(
                            "clipboard_sync medium worker proxy reader failed ({err:#}); child_status={status:?}"
                        ),
                        None => crate::diag!(
                            "clipboard_sync medium worker exited unexpectedly (stdout EOF); child_status={status:?}"
                        ),
                    }
                }
            })
            .context("spawn clipboard sync proxy I/O thread")?;

        Ok(Self {
            stdin,
            next_req: AtomicU64::new(1),
            pending_reads,
            active_streams,
            shutting_down,
            child: child_slot,
            runtime: Mutex::new(Some(MediumWorkerRuntime {
                _job: job,
                reader_thread: Some(reader_thread),
            })),
        })
    }

    fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let Some(mut rt) = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        self.active_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.send(&HostToWorker::Shutdown);
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // Give the medium-integrity worker a brief bounded window to clear any
            // owned remote clipboard placeholder before force-terminating it.
            // SAFETY: waits at most 300ms on owned child process handle.
            unsafe {
                let _ = WaitForSingleObject(HANDLE(child.as_raw_handle()), 300);
            }
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if let Some(t) = rt.reader_thread.take() {
            let _ = t.join();
        }
    }

    fn send(&self, msg: &HostToWorker) {
        let mut w = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let _ = write_frame(&mut *w, msg, &[]);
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
            .recv_timeout(LOCAL_READ_IPC_TIMEOUT)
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
        write_frame(&mut *w, msg, &[]).map_err(|err| match err {
            FrameWriteError::Validation(e) => e,
            FrameWriteError::Io(e) => anyhow::Error::from(e),
        })
    }
}

struct IpcByteStream {
    stream_id: u64,
    rx: mpsc::Receiver<Result<Option<Vec<u8>>>>,
    stdout: Arc<Mutex<BufWriter<std::io::Stdout>>>,
    channels: StreamChannelMap,
    finished: bool,
    remote_done: bool,
}

impl RemoteByteStream for IpcByteStream {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        {
            let mut w = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = write_frame(
                &mut *w,
                &WorkerToHost::ReadChunk {
                    stream_id: self.stream_id,
                },
                &[],
            ) {
                self.finished = true;
                return Err(match err {
                    FrameWriteError::Validation(e) => e,
                    FrameWriteError::Io(e) => anyhow::Error::from(e),
                });
            }
        }
        match self.rx.recv_timeout(FILE_CHUNK_IPC_TIMEOUT) {
            Ok(Ok(Some(data))) => Ok(Some(data)),
            Ok(Ok(None)) => {
                self.finished = true;
                self.remote_done = true;
                Ok(None)
            }
            Ok(Err(err)) => {
                self.finished = true;
                self.remote_done = true;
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
        if !self.remote_done {
            let mut w = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write_frame(
                &mut *w,
                &WorkerToHost::CloseFile {
                    stream_id: self.stream_id,
                },
                &[],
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
            .recv_timeout(fetch_format_ipc_timeout(format))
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
        // Pull-based: at most one chunk is in flight per stream so the worker
        // stdin demux loop can always use non-blocking `try_send`.
        let (chunk_tx, chunk_rx) = mpsc::sync_channel(1);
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
            remote_done: false,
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
    let native = Arc::new(NativeClipboardSync::start(
        Arc::clone(&fetcher) as Arc<dyn RemoteFetcher>,
        ev_tx,
    )?);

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
                match write_frame(&mut *w, &msg, &[]) {
                    Ok(()) => {}
                    Err(FrameWriteError::Validation(err)) => {
                        crate::diag!(
                            "clipboard_sync worker dropped oversized local offer: {err:#}"
                        );
                    }
                    Err(FrameWriteError::Io(_)) => break,
                }
            }
        })?;

    let mut stdin = BufReader::new(std::io::stdin());
    while let Ok(Some((cmd, payload))) = read_frame::<HostToWorker>(&mut stdin) {
        match cmd {
            HostToWorker::ApplyRemoteOffer(offer) => native.apply_remote_offer(offer),
            HostToWorker::ClearRemote => native.clear_remote(),
            HostToWorker::ReadLocalFormat {
                req_id,
                generation,
                format,
            } => {
                // Dispatch off the stdin demux loop so a concurrent `WM_RENDERFORMAT`
                // on the STA thread waiting for `HostToWorker::FetchFormatReply` can
                // never AB-BA deadlock against this read.
                let native = Arc::clone(&native);
                let out = Arc::clone(&stdout);
                thread::spawn(move || {
                    let read = match native.read_local_format(generation, format) {
                        Ok(bytes) if !bytes.is_empty() => Some(bytes),
                        Ok(_) => {
                            crate::diag!(
                                "clipboard_sync worker local format empty gen={generation} fmt={format:?}"
                            );
                            None
                        }
                        Err(err) => {
                            crate::diag!(
                                "clipboard_sync worker local format failed gen={generation} fmt={format:?}: {err:#}"
                            );
                            None
                        }
                    };
                    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(bytes) = read {
                        if let Err(FrameWriteError::Validation(err)) = write_frame(
                            &mut *w,
                            &WorkerToHost::ReadLocalFormatReply { req_id, ok: true },
                            &bytes,
                        ) {
                            crate::diag!("clipboard_sync local format reply rejected: {err:#}");
                            let _ = write_frame(
                                &mut *w,
                                &WorkerToHost::ReadLocalFormatReply { req_id, ok: false },
                                &[],
                            );
                        }
                    } else {
                        let _ = write_frame(
                            &mut *w,
                            &WorkerToHost::ReadLocalFormatReply { req_id, ok: false },
                            &[],
                        );
                    }
                });
            }
            HostToWorker::FetchFormatReply { req_id, ok } => {
                if let Some(tx) = fetcher
                    .pending_formats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req_id)
                {
                    let reply = (ok && !payload.is_empty()).then_some(payload);
                    let _ = tx.send(reply);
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
            HostToWorker::FileChunk { stream_id, eof } => {
                let tx = if eof {
                    fetcher
                        .stream_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&stream_id)
                } else {
                    fetcher
                        .stream_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&stream_id)
                        .cloned()
                };
                if let Some(tx) = tx {
                    let item = if eof || payload.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(payload))
                    };
                    let _ = tx.try_send(item);
                }
            }
            HostToWorker::FileError { stream_id } => {
                if let Some(tx) = fetcher
                    .stream_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&stream_id)
                {
                    let _ = tx.try_send(Err(anyhow::anyhow!("remote file stream failed")));
                }
            }
            HostToWorker::Shutdown => break,
        }
    }

    native.shutdown();
    drop(native);
    let _ = ev_thread.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn binary_trailer_handles_large_payload_and_rejects_oversize_without_corrupting_stream() {
        let mut wire = Vec::new();

        // A 20 MiB raw payload previously expanded ~3.6x in JSON and breached the
        // 64.5 MiB frame limit, causing the worker stdin loop to exit permanently.
        let large = vec![0xABu8; 20 * 1024 * 1024];
        write_frame(
            &mut wire,
            &WorkerToHost::ReadLocalFormatReply {
                req_id: 7,
                ok: true,
            },
            &large,
        )
        .unwrap();
        let after_large = wire.len();

        // Oversized chunk must fail validation BEFORE writing any bytes to the pipe.
        let oversized_chunk = vec![0u8; CHUNK_BYTES + 1];
        let err = write_frame(
            &mut wire,
            &HostToWorker::FileChunk {
                stream_id: 1,
                eof: false,
            },
            &oversized_chunk,
        );
        assert!(matches!(err, Err(FrameWriteError::Validation(_))));
        assert_eq!(
            wire.len(),
            after_large,
            "validation failure must not emit partial bytes onto the pipe"
        );

        // Subsequent valid frame must still decode cleanly from the same stream.
        write_frame(&mut wire, &WorkerToHost::LocalCleared, &[]).unwrap();

        let mut cursor = Cursor::new(wire);
        let (msg1, bin1) = read_frame::<WorkerToHost>(&mut cursor).unwrap().unwrap();
        assert!(matches!(
            msg1,
            WorkerToHost::ReadLocalFormatReply {
                req_id: 7,
                ok: true
            }
        ));
        assert_eq!(bin1.len(), large.len());
        assert_eq!(bin1[0], 0xAB);
        assert_eq!(bin1[bin1.len() - 1], 0xAB);

        let (msg2, bin2) = read_frame::<WorkerToHost>(&mut cursor).unwrap().unwrap();
        assert!(matches!(msg2, WorkerToHost::LocalCleared));
        assert!(bin2.is_empty());
        assert!(read_frame::<WorkerToHost>(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn read_frame_rejects_unexpected_or_oversized_binary_trailer_before_allocating() {
        let craft = |header_json: &[u8], bin_len: u32| {
            let mut buf = Vec::new();
            buf.extend_from_slice(&(header_json.len() as u32).to_le_bytes());
            buf.extend_from_slice(header_json);
            buf.extend_from_slice(&bin_len.to_le_bytes());
            buf
        };

        // Control frame carrying non-zero trailer bytes must fail before allocating.
        let clear = serde_json::to_vec(&HostToWorker::ClearRemote).unwrap();
        assert!(read_frame::<HostToWorker>(&mut Cursor::new(craft(&clear, 1))).is_err());

        // `ok: false` format reply and `eof: true` chunk forbid non-zero trailers.
        let no_payload = serde_json::to_vec(&HostToWorker::FetchFormatReply {
            req_id: 1,
            ok: false,
        })
        .unwrap();
        assert!(read_frame::<HostToWorker>(&mut Cursor::new(craft(&no_payload, 1))).is_err());

        let eof_chunk = serde_json::to_vec(&HostToWorker::FileChunk {
            stream_id: 1,
            eof: true,
        })
        .unwrap();
        assert!(read_frame::<HostToWorker>(&mut Cursor::new(craft(&eof_chunk, 1))).is_err());

        // Huge claimed lengths must fail per-message validation before allocating.
        let data_chunk = serde_json::to_vec(&HostToWorker::FileChunk {
            stream_id: 1,
            eof: false,
        })
        .unwrap();
        assert!(
            read_frame::<HostToWorker>(&mut Cursor::new(craft(
                &data_chunk,
                (CHUNK_BYTES + 1) as u32
            )))
            .is_err()
        );
        assert!(
            read_frame::<HostToWorker>(&mut Cursor::new(craft(&data_chunk, u32::MAX))).is_err()
        );

        let ok_format = serde_json::to_vec(&HostToWorker::FetchFormatReply {
            req_id: 2,
            ok: true,
        })
        .unwrap();
        assert!(read_frame::<HostToWorker>(&mut Cursor::new(craft(&ok_format, u32::MAX))).is_err());
    }
}
