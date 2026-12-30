//! Bounded containment for native capture/codec calls that may never return.
//!
//! Terminating this worker reclaims its process, not a wedged CaptureService
//! session. A fault is sticky: this supervisor never creates a replacement.

use crate::{
    media_heartbeat::MediaHeartbeat,
    media_ipc::{Command, Event, SceneSpec, read_event, write_command},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use anyremote_session::media::VideoFrame;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command as ProcessCommand, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{CREATE_NO_WINDOW, WaitForSingleObject},
        },
    },
    core::PCWSTR,
};

/// Bounds genuinely wedged `CaptureService` or GPU driver calls while leaving
/// headroom for on-demand worker startup plus D3D11/WGC/MFT initialization
/// during multi-process application launches (such as Electron/Chromium).
const OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const INITIAL_ENCODE_TIMEOUT: Duration = Duration::from_secs(15);
const KILL_TIMEOUT: Duration = Duration::from_secs(2);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const COMMAND_CAPACITY: usize = crate::media_ipc::COMMAND_CAPACITY;
const ACTIVE_FRAMES: usize = crate::media_delivery::ACTIVE_MAX_IN_FLIGHT as usize;
/// Hold more than two full active-window in-flight bursts so pipelined frames
/// across transient backpressure or scene transitions never trip a false
/// overflow, while still bounding frame payload memory against a runaway worker.
const FRAME_CAPACITY: usize = ACTIVE_FRAMES * 2 + 2;
/// Each pipelined frame can emit interleaved Busy/Encoding/Encoded/Frame
/// notices alongside parent command-write completions before `Runtime` polls.
const NOTICE_CAPACITY: usize = FRAME_CAPACITY * 8 + COMMAND_CAPACITY;
const MAX_LOG_LINE: usize = 64 * 1024;
const IPC_READ_BUFFER_BYTES: usize = 512 * 1024;
const IPC_WRITE_BUFFER_BYTES: usize = 64 * 1024;

const _: () = {
    assert!(FRAME_CAPACITY > ACTIVE_FRAMES);
    assert!(NOTICE_CAPACITY >= FRAME_CAPACITY * 8 + COMMAND_CAPACITY);
    assert!(COMMAND_CAPACITY >= ACTIVE_FRAMES * 2);
};

pub(crate) enum Output {
    Feedback(u64, anyremote_session::drag_feedback::Packet),
    Frame {
        revision: u64,
        frame: Box<VideoFrame>,
    },
    Invalidated {
        attachment: u64,
        revision: u64,
    },
}

struct Stamped {
    at: Instant,
    notice: Notice,
}

enum Notice {
    Event(Event),
    Written(u64),
    Eof,
}

#[derive(Default)]
struct Inbox {
    notices: VecDeque<Stamped>,
    frames: usize,
    failure: Option<String>,
}

impl Inbox {
    fn push(&mut self, notice: Notice, at: Instant, timeout: Duration) {
        if self.failure.is_some() {
            return;
        }
        // Only an adjacent, unconsumed begin/end pair can disappear. If the
        // actor already saw begin, or another event intervened, preserve end
        // in FIFO order. Check elapsed time before compacting so a stalled
        // operation cannot hide its timeout by eventually returning.
        if matches!(&notice, Notice::Event(Event::Busy { active: false }))
            && let Some(Stamped {
                at: started,
                notice: Notice::Event(Event::Busy { active: true }),
            }) = self.notices.back()
        {
            if at.saturating_duration_since(*started) >= timeout {
                self.failure = Some("media worker native media operation timed out".into());
            } else {
                self.notices.pop_back();
            }
            return;
        }
        if matches!(&notice, Notice::Event(Event::Feedback(..))) {
            self.notices
                .retain(|n| !matches!(n.notice, Notice::Event(Event::Feedback(..))));
        }
        let frame = matches!(&notice, Notice::Event(Event::Frame { .. }));
        if self.notices.len() == NOTICE_CAPACITY || (frame && self.frames == FRAME_CAPACITY) {
            self.failure = Some("media worker event queue overflow".into());
        } else {
            self.frames += usize::from(frame);
            self.notices.push_back(Stamped { at, notice });
        }
    }
}

struct Shared {
    inbox: Mutex<Inbox>,
    changed: Condvar,
    dirty: AtomicBool,
    stopping: AtomicBool,
    thread_id: u32,
    wake: u32,
    timeout: Duration,
    #[cfg(test)]
    stderr_reads: Mutex<(usize, usize)>,
    #[cfg(test)]
    stderr_read_changed: Condvar,
}

impl Shared {
    #[cfg(test)]
    fn record_stderr_read(&self, bytes: usize) {
        let mut reads = self.stderr_reads.lock().unwrap();
        reads.0 += bytes;
        reads.1 += 1;
        self.stderr_read_changed.notify_all();
    }

    fn push(&self, notice: Notice) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|error| error.into_inner());
        inbox.push(notice, Instant::now(), self.timeout);
        self.dirty.store(true, Ordering::Release);
        drop(inbox);
        self.changed.notify_one();
        crate::native::wake_thread(self.thread_id, self.wake);
    }

    /// Routine per-frame `Command::Credit` write completions do not require
    /// an extra `PostThreadMessageW` wakeup on the actor thread unless the
    /// inbox is filling up or shutdown is active; the next frame or deadline
    /// drains them cleanly while `changed` still wakes synchronous waiters.
    fn push_write_complete(&self, serial: u64, urgent: bool) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|error| error.into_inner());
        inbox.push(Notice::Written(serial), Instant::now(), self.timeout);
        self.dirty.store(true, Ordering::Release);
        let should_wake = urgent
            || inbox.notices.len() >= COMMAND_CAPACITY / 2
            || inbox.failure.is_some()
            || self.stopping.load(Ordering::Acquire);
        drop(inbox);
        self.changed.notify_one();
        if should_wake {
            crate::native::wake_thread(self.thread_id, self.wake);
        }
    }

    fn fail(&self, message: String) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|error| error.into_inner());
        inbox.failure.get_or_insert(message);
        self.dirty.store(true, Ordering::Release);
        drop(inbox);
        self.changed.notify_one();
        crate::native::wake_thread(self.thread_id, self.wake);
    }

    fn wait(&self, timeout: Duration) {
        let inbox = self.inbox.lock().unwrap_or_else(|error| error.into_inner());
        if inbox.notices.is_empty() && inbox.failure.is_none() {
            let _ = self.changed.wait_timeout(inbox, timeout);
        }
    }
}

struct Outbound {
    serial: u64,
    command: Command,
}

struct WritePending {
    serial: u64,
    deadline: Instant,
    keyframe: Option<u64>,
    refresh: Option<u64>,
    rate_scale: bool,
}

struct Operation {
    id: u64,
    deadline: Instant,
}

struct SceneUpdate {
    scene: Option<SceneSpec>,
    deadline: Instant,
}

#[derive(Default)]
struct Progress {
    startup: Option<Instant>,
    configure: Option<Operation>,
    queued: Option<SceneUpdate>,
    stop: Option<Operation>,
    busy: Option<Instant>,
    encoding: Option<(u64, Instant)>,
}

impl Progress {
    fn set_busy(&mut self, active: bool, at: Instant, timeout: Duration) {
        if active {
            self.busy.get_or_insert(at + timeout);
        } else {
            self.busy = None;
        }
    }

    fn begin_encoding(&mut self, attachment: u64, at: Instant, timeout: Duration) -> Result<()> {
        if let Some((current, _)) = self.encoding {
            ensure!(current == attachment, "overlapping encoder attachments");
        } else {
            self.encoding = Some((attachment, at + timeout));
        }
        Ok(())
    }

    fn end_encoding(&mut self, attachment: u64) -> Result<()> {
        if let Some((current, _)) = self.encoding {
            ensure!(current == attachment, "mismatched encoder completion");
        }
        self.encoding = None;
        Ok(())
    }

    fn queue(&mut self, scene: Option<SceneSpec>, deadline: Instant) {
        if let Some(queued) = &mut self.queued {
            // Updating the latest scene cannot keep an unresponsive worker alive.
            queued.scene = scene;
        } else {
            self.queued = Some(SceneUpdate { scene, deadline });
        }
    }

    fn deadline(&self) -> Option<Instant> {
        [
            self.startup,
            self.configure.as_ref().map(|item| item.deadline),
            self.queued.as_ref().map(|item| item.deadline),
            self.stop.as_ref().map(|item| item.deadline),
            self.busy,
            self.encoding.map(|(_, deadline)| deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn expired(&self, now: Instant) -> Option<&'static str> {
        let elapsed = |deadline: Option<Instant>| deadline.is_some_and(|deadline| now >= deadline);
        if elapsed(self.startup) {
            Some("startup")
        } else if elapsed(self.configure.as_ref().map(|item| item.deadline)) {
            Some("configuration")
        } else if elapsed(self.queued.as_ref().map(|item| item.deadline)) {
            Some("queued configuration")
        } else if elapsed(self.stop.as_ref().map(|item| item.deadline)) {
            Some("shutdown")
        } else if elapsed(self.busy) {
            Some("native media operation")
        } else if elapsed(self.encoding.map(|(_, deadline)| deadline)) {
            Some("encoding")
        } else {
            None
        }
    }
}

pub(crate) struct MediaProcess {
    child: Child,
    // The last handle closes only after process-exit confirmation was attempted.
    job: OwnedHandle,
    heartbeat: Option<Arc<MediaHeartbeat>>,
    commands: Option<SyncSender<Outbound>>,
    threads: Vec<JoinHandle<()>>,
    shared: Arc<Shared>,
    progress: Progress,
    writes: VecDeque<WritePending>,
    output: VecDeque<Output>,
    desired: Option<Option<SceneSpec>>,
    next_operation: u64,
    next_write: u64,
    last_bitrate_scale: u8,
    pending_bitrate_scale: Option<u8>,
    last_video_codec: anyremote_session::media::VideoCodec,
    timeout: Duration,
    last_exit_check: Option<Instant>,
    first_frame_encoded: bool,
    ready: bool,
    stop_applied: bool,
    output_closed: bool,
    exited: bool,
    shutdown_started: bool,
    failure: Option<String>,
    termination_error: Option<String>,
}

impl MediaProcess {
    #[cfg(test)]
    pub(crate) fn idle_test_worker() -> Self {
        let mut worker = tests::worker("normal");
        tests::ready(&mut worker);
        worker
    }

    #[cfg(test)]
    pub(crate) fn barrier_test_worker() -> Self {
        let mut worker = tests::worker("barrier_credit");
        tests::ready(&mut worker);
        worker
    }

    #[cfg(test)]
    pub(crate) fn stall_config_test_worker() -> Self {
        let mut worker = tests::worker("stall_config");
        tests::ready(&mut worker);
        worker
    }

    pub(crate) fn new(
        software: bool,
        diagnostics: bool,
        thread_id: u32,
        wake: u32,
    ) -> Result<Self> {
        let heartbeat = Arc::new(MediaHeartbeat::create()?);
        let mut command =
            ProcessCommand::new(std::env::current_exe().context("locate media worker executable")?);
        command.arg("--media-worker");
        if software {
            command.arg("--software");
        }
        if diagnostics {
            command.arg("--diagnostics");
        }
        command.arg("--heartbeat-handle");
        command.arg(heartbeat.raw_handle().to_string());
        // Do not copy connection arguments, credentials, or application-specific
        // environment into the media process. These are Windows runtime paths.
        command.env_clear();
        for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "LOCALAPPDATA"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let spawned = Self::spawn(
            command,
            thread_id,
            wake,
            OPERATION_TIMEOUT,
            Some(Arc::clone(&heartbeat)),
        );
        heartbeat.clear_inherit();
        spawned
    }

    fn spawn(
        mut command: ProcessCommand,
        thread_id: u32,
        wake: u32,
        timeout: Duration,
        heartbeat: Option<Arc<MediaHeartbeat>>,
    ) -> Result<Self> {
        let job = create_job()?;
        let started = Instant::now();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .context("start isolated media worker")?;
        // SAFETY: both handles are owned and live. The child waits for a first
        // command before initializing capture, and no writer exists yet.
        if let Err(error) = unsafe { AssignProcessToJobObject(handle(&job), handle(&child)) } {
            let killed = child.kill();
            let confirmed = wait_process(&child, KILL_TIMEOUT);
            bail!("assign media worker job: {error}; terminate={killed:?}; exit={confirmed:?}");
        }
        let input = child.stdin.take().context("missing media worker stdin")?;
        let output = child.stdout.take().context("missing media worker stdout")?;
        let diagnostics = child.stderr.take().context("missing media worker stderr")?;
        let (commands, receiver) = mpsc::sync_channel::<Outbound>(COMMAND_CAPACITY);
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox::default()),
            changed: Condvar::new(),
            dirty: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            thread_id,
            wake,
            timeout,
            #[cfg(test)]
            stderr_reads: Mutex::new((0, 0)),
            #[cfg(test)]
            stderr_read_changed: Condvar::new(),
        });
        let mut process = Self {
            child,
            job,
            heartbeat,
            commands: Some(commands),
            threads: Vec::new(),
            shared: Arc::clone(&shared),
            progress: Progress {
                startup: Some(started + timeout),
                ..Progress::default()
            },
            writes: VecDeque::new(),
            output: VecDeque::new(),
            desired: None,
            next_operation: 1,
            next_write: 1,
            last_bitrate_scale: 100,
            pending_bitrate_scale: None,
            last_video_codec: anyremote_session::media::VideoCodec::H264,
            timeout,
            last_exit_check: None,
            first_frame_encoded: false,
            ready: false,
            stop_applied: false,
            output_closed: false,
            exited: false,
            shutdown_started: false,
            failure: None,
            termination_error: None,
        };
        let reader = Arc::clone(&shared);
        process.threads.push(
            thread::Builder::new()
                .name("media-ipc-read".into())
                .spawn(move || {
                    let mut output = BufReader::with_capacity(IPC_READ_BUFFER_BYTES, output);
                    while !reader.stopping.load(Ordering::Acquire) {
                        match read_event(&mut output) {
                            Ok(event) => reader.push(Notice::Event(event)),
                            Err(error) => {
                                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                                    error.kind() == std::io::ErrorKind::UnexpectedEof
                                }) {
                                    reader.push(Notice::Eof);
                                } else if !reader.stopping.load(Ordering::Acquire) {
                                    reader.fail(format!("read media worker IPC: {error:#}"));
                                }
                                break;
                            }
                        }
                    }
                })
                .context("start media IPC reader")?,
        );
        process.threads.push(
            thread::Builder::new()
                .name("media-stderr-read".into())
                .spawn({
                    let logger = Arc::clone(&shared);
                    move || {
                        let mut diagnostics = BufReader::new(diagnostics);
                        loop {
                            match read_log_line(&mut diagnostics) {
                                Ok(Some(line)) => {
                                    #[cfg(test)]
                                    logger.record_stderr_read(line.len());
                                    // Serialize complete lines with Host diagnostics.
                                    // Keep draining if the parent's sink closes so
                                    // a full pipe cannot block the worker's cleanup.
                                    crate::logging::write_diagnostic(|sink| sink.write_all(&line));
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    if !logger.stopping.load(Ordering::Acquire) {
                                        logger.fail(format!("read media worker stderr: {error:#}"));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                })
                .context("start media stderr reader")?,
        );
        process.threads.push(
            thread::Builder::new()
                .name("media-ipc-write".into())
                .spawn(move || {
                    let mut input = BufWriter::with_capacity(IPC_WRITE_BUFFER_BYTES, input);
                    while let Ok(outbound) = receiver.recv() {
                        if shared.stopping.load(Ordering::Acquire) {
                            break;
                        }
                        if let Err(error) = write_command(&mut input, &outbound.command) {
                            if !shared.stopping.load(Ordering::Acquire) {
                                shared.fail(format!("write media worker IPC: {error:#}"));
                            }
                            break;
                        }
                        let urgent = !matches!(outbound.command, Command::Credit { .. });
                        shared.push_write_complete(outbound.serial, urgent);
                    }
                })
                .context("start media IPC writer")?,
        );
        Ok(process)
    }

    pub(crate) fn set_scene(&mut self, scene: Option<SceneSpec>) -> Result<()> {
        self.poll()?;
        self.ensure_running()?;
        if self.desired.as_ref() == Some(&scene) {
            return Ok(());
        }
        let attachment = scene.as_ref().map(|scene| scene.identity.id);
        self.output
            .retain(|output| Some(output.attachment()) == attachment);
        let timeout = if scene.is_none() {
            self.timeout.min(TEARDOWN_TIMEOUT)
        } else {
            self.timeout
        };
        self.desired = Some(scene.clone());
        self.progress.queue(scene, Instant::now() + timeout);
        self.dispatch_scene()
    }

    pub(crate) fn sent(&mut self, attachment: u64, delivered: bool) -> Result<()> {
        self.poll()?;
        self.ensure_running()?;
        self.enqueue(
            Command::Credit {
                attachment,
                delivered,
            },
            Instant::now() + self.timeout,
        )
    }

    pub(crate) fn request_keyframe(&mut self, attachment: u64) -> Result<()> {
        self.poll()?;
        self.ensure_running()?;
        if self
            .writes
            .iter()
            .any(|write| write.keyframe == Some(attachment))
        {
            return Ok(());
        }
        self.enqueue(
            Command::Keyframe { attachment },
            Instant::now() + self.timeout,
        )
    }

    pub(crate) fn refresh_frame(&mut self, attachment: u64) -> Result<()> {
        self.poll()?;
        self.ensure_running()?;
        if self
            .writes
            .iter()
            .any(|write| write.refresh == Some(attachment) || write.keyframe == Some(attachment))
        {
            return Ok(());
        }
        self.enqueue(
            Command::RefreshFrame { attachment },
            Instant::now() + self.timeout,
        )
    }

    pub(crate) fn set_bitrate_scale(&mut self, scale_pct: u8) -> Result<()> {
        let clamped = scale_pct.clamp(crate::encoder_worker::MIN_RATE_SCALE_PCT, 100);
        if self.last_bitrate_scale == clamped && self.pending_bitrate_scale.is_none() {
            return Ok(());
        }
        self.poll()?;
        self.ensure_running()?;
        if self.writes.iter().any(|write| write.rate_scale) {
            self.pending_bitrate_scale = Some(clamped);
            return Ok(());
        }
        self.pending_bitrate_scale = None;
        if self.last_bitrate_scale == clamped {
            return Ok(());
        }
        self.last_bitrate_scale = clamped;
        self.enqueue(
            Command::SetBitrateScale { scale_pct: clamped },
            Instant::now() + self.timeout,
        )
    }

    pub(crate) fn set_video_codec(
        &mut self,
        codec: anyremote_session::media::VideoCodec,
    ) -> Result<()> {
        if self.last_video_codec == codec {
            return Ok(());
        }
        self.poll()?;
        self.ensure_running()?;
        self.last_video_codec = codec;
        self.enqueue(
            Command::SetVideoCodec { codec },
            Instant::now() + self.timeout,
        )
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        self.failure.is_none()
            && (!self.output.is_empty() || self.shared.dirty.load(Ordering::Acquire))
    }

    /// True only when this worker is healthy, initialized, and has no
    /// in-flight or queued scene configuration (such as a retiring WGC
    /// `Configure(None)` teardown that may still be closing a destroyed HWND).
    pub(crate) fn is_idle(&self) -> bool {
        self.failure.is_none()
            && self.ready
            && !self.shutdown_started
            && !self.exited
            && self.progress.configure.is_none()
            && self.progress.queued.is_none()
            && self.progress.busy.is_none()
            && !self.heartbeat.as_ref().is_some_and(|hb| hb.is_busy())
    }

    /// True once a failed worker's terminated child process has actually
    /// exited so its route slot can safely be reclaimed.
    pub(crate) fn is_reclaimable_failed(&mut self) -> bool {
        if self.failure.is_none() {
            return false;
        }
        if !self.exited
            && let Ok(Some(_)) = self.child.try_wait()
        {
            self.exited = true;
        }
        self.exited
    }

    pub(crate) fn take(&mut self) -> Result<Option<Output>> {
        self.poll()?;
        let output = self.output.pop_front();
        self.wake_pending();
        Ok(output)
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.failure.is_some() || self.exited {
            return None;
        }
        let mut earliest = self
            .progress
            .deadline()
            .into_iter()
            .chain(self.writes.iter().map(|write| write.deadline))
            .min();
        if let Some(heartbeat) = &self.heartbeat {
            let encode_timeout = if self.first_frame_encoded || heartbeat.has_encoded_any() {
                self.timeout
            } else {
                self.timeout.max(INITIAL_ENCODE_TIMEOUT)
            };
            if let Some(hb_deadline) = heartbeat.deadline(self.timeout, encode_timeout) {
                earliest = Some(earliest.map_or(hb_deadline, |cur| cur.min(hb_deadline)));
            } else if self.desired.as_ref().is_some_and(Option::is_some) {
                // Supervision upper bound while a scene is attached so a silent
                // child WGC/driver hang is detected without per-frame Busy IPC.
                let bound = Instant::now() + self.timeout;
                earliest = Some(earliest.map_or(bound, |cur| cur.min(bound)));
            }
        }
        earliest
    }

    pub(crate) fn status_summary(&self) -> String {
        let busy =
            self.progress.busy.is_some() || self.heartbeat.as_ref().is_some_and(|hb| hb.is_busy());
        let enc = self.progress.encoding.map(|(a, _)| a).or_else(|| {
            self.heartbeat
                .as_ref()
                .and_then(|hb| hb.encoding_attachment())
        });
        format!(
            "rdy={} cfg={} q={} busy={} enc={:?} wr={} out={} fail={}",
            self.ready,
            self.progress.configure.is_some(),
            self.progress.queued.is_some(),
            busy,
            enc,
            self.writes.len(),
            self.output.len(),
            self.failure.is_some(),
        )
    }

    fn ensure_running(&self) -> Result<()> {
        ensure!(
            !self.shutdown_started && !self.exited,
            "media worker has stopped"
        );
        Ok(())
    }

    fn operation(&mut self) -> Result<u64> {
        let id = self.next_operation;
        self.next_operation = id
            .checked_add(1)
            .context("media operation sequence exhausted")?;
        Ok(id)
    }

    fn dispatch_scene(&mut self) -> Result<()> {
        if self.ready
            && self.progress.configure.is_none()
            && !self.shutdown_started
            && let Some(queued) = self.progress.queued.take()
        {
            let id = self.operation()?;
            self.enqueue(
                Command::Configure {
                    operation: id,
                    scene: queued.scene,
                },
                queued.deadline,
            )?;
            self.progress.configure = Some(Operation {
                id,
                deadline: queued.deadline,
            });
        }
        Ok(())
    }

    fn enqueue(&mut self, command: Command, deadline: Instant) -> Result<()> {
        if self.writes.len() == COMMAND_CAPACITY {
            return self.fault("media worker command queue overflow".into());
        }
        let serial = self.next_write;
        self.next_write = serial
            .checked_add(1)
            .context("media write sequence exhausted")?;
        let keyframe = match &command {
            Command::Keyframe { attachment } => Some(*attachment),
            _ => None,
        };
        let refresh = match &command {
            Command::RefreshFrame { attachment } => Some(*attachment),
            _ => None,
        };
        let rate_scale = matches!(&command, Command::SetBitrateScale { .. });
        let result = self
            .commands
            .as_ref()
            .context("media worker command pipe is closed")?
            .try_send(Outbound { serial, command });
        match result {
            Ok(()) => {
                self.writes.push_back(WritePending {
                    serial,
                    deadline,
                    keyframe,
                    refresh,
                    rate_scale,
                });
                Ok(())
            }
            Err(TrySendError::Full(_)) => self.fault("media worker command queue overflow".into()),
            Err(TrySendError::Disconnected(_)) => self.fault("media worker writer stopped".into()),
        }
    }

    fn poll(&mut self) -> Result<()> {
        if self.failure.is_some() {
            return self.report_fault();
        }
        if self.shared.dirty.load(Ordering::Acquire) {
            for _ in 0..NOTICE_CAPACITY {
                let (failure, stamped) = {
                    let mut inbox = self
                        .shared
                        .inbox
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let stamped = inbox.notices.pop_front();
                    if stamped.as_ref().is_some_and(|item| {
                        matches!(&item.notice, Notice::Event(Event::Frame { .. }))
                    }) {
                        inbox.frames -= 1;
                    }
                    let failure = inbox.failure.take();
                    if inbox.notices.is_empty() && inbox.failure.is_none() {
                        self.shared.dirty.store(false, Ordering::Release);
                    }
                    (failure, stamped)
                };
                if let Some(failure) = failure {
                    return self.fault(failure);
                }
                let Some(stamped) = stamped else {
                    break;
                };
                if let Some(operation) = self.expired(stamped.at) {
                    return self.fault(format!("media worker {operation} timed out"));
                }
                if let Err(error) = self.apply(stamped) {
                    return self.fault(format!("media worker protocol: {error:#}"));
                }
            }
        }
        let should_check_exit = !self.exited
            && (!self.ready
                || self.shutdown_started
                || self.output_closed
                || self
                    .last_exit_check
                    .is_none_or(|last| last.elapsed() >= EXIT_POLL_INTERVAL));
        if should_check_exit {
            self.last_exit_check = Some(Instant::now());
            let status = match self.child.try_wait() {
                Ok(status) => status,
                Err(error) => return self.fault(format!("query media worker exit: {error}")),
            };
            if let Some(status) = status {
                self.exited = true;
                // The process handle can signal before the reader has consumed its
                // final Applied event. EOF establishes that no reply remains.
                if !self.shutdown_started
                    || !status.success()
                    || (self.output_closed && !self.stop_applied)
                {
                    return self.fault(format!("media worker exited unexpectedly: {status}"));
                }
            }
        }
        if !(self.exited && self.stop_applied)
            && let Some(operation) = self.expired(Instant::now())
        {
            return self.fault(format!("media worker {operation} timed out"));
        }
        self.dispatch_scene()?;
        if !self.shutdown_started
            && !self.exited
            && !self.writes.iter().any(|write| write.rate_scale)
            && let Some(clamped) = self.pending_bitrate_scale.take()
            && clamped != self.last_bitrate_scale
        {
            self.last_bitrate_scale = clamped;
            self.enqueue(
                Command::SetBitrateScale { scale_pct: clamped },
                Instant::now() + self.timeout,
            )?;
        }
        Ok(())
    }

    fn wake_pending(&self) {
        if !self.output.is_empty() || self.shared.dirty.load(Ordering::Acquire) {
            crate::native::wake_thread(self.shared.thread_id, self.shared.wake);
        }
    }

    fn expired(&self, now: Instant) -> Option<&'static str> {
        self.progress
            .expired(now)
            .or_else(|| {
                self.writes
                    .iter()
                    .any(|write| now >= write.deadline)
                    .then_some("IPC write")
            })
            .or_else(|| {
                let heartbeat = self.heartbeat.as_ref()?;
                let encode_timeout = if self.first_frame_encoded || heartbeat.has_encoded_any() {
                    self.timeout
                } else {
                    self.timeout.max(INITIAL_ENCODE_TIMEOUT)
                };
                heartbeat.expired(self.timeout, encode_timeout)
            })
    }

    fn apply(&mut self, stamped: Stamped) -> Result<()> {
        let at = stamped.at;
        match stamped.notice {
            Notice::Written(serial) => {
                ensure!(
                    self.writes
                        .front()
                        .is_some_and(|write| write.serial == serial),
                    "unexpected write completion"
                );
                self.writes.pop_front();
            }
            Notice::Eof => {
                ensure!(self.shutdown_started, "worker closed its output pipe");
                self.output_closed = true;
            }
            Notice::Event(Event::Ready) => {
                ensure!(!self.ready, "duplicate ready event");
                self.ready = true;
                self.progress.startup = None;
                if let Some(queued) = &mut self.progress.queued {
                    queued.deadline = queued.deadline.max(at + self.timeout);
                }
            }
            Notice::Event(Event::Applied { operation }) => {
                if self
                    .progress
                    .configure
                    .as_ref()
                    .is_some_and(|pending| pending.id == operation)
                {
                    self.progress.configure = None;
                } else if self
                    .progress
                    .stop
                    .as_ref()
                    .is_some_and(|pending| pending.id == operation)
                {
                    // Keep the stop deadline until the process actually exits.
                    self.stop_applied = true;
                } else {
                    bail!("unexpected applied operation {operation}");
                }
            }
            Notice::Event(Event::Busy { active }) => {
                self.progress.set_busy(active, at, self.timeout);
            }
            Notice::Event(Event::Encoding { attachment }) => {
                let encode_timeout = if self.first_frame_encoded {
                    self.timeout
                } else {
                    self.timeout.max(INITIAL_ENCODE_TIMEOUT)
                };
                self.progress
                    .begin_encoding(attachment, at, encode_timeout)?;
            }
            Notice::Event(Event::Feedback(revision, p)) => {
                self.output.retain(|o| !matches!(o, Output::Feedback(..)));
                self.push_output(Output::Feedback(revision, p))?;
            }
            Notice::Event(Event::Encoded { attachment }) => {
                self.progress.end_encoding(attachment)?;
                self.first_frame_encoded = true;
            }
            Notice::Event(Event::Frame { revision, frame }) => {
                self.first_frame_encoded = true;
                if self
                    .progress
                    .encoding
                    .is_some_and(|(attachment, _)| attachment == frame.header.attachment)
                {
                    self.progress.encoding = None;
                }
                self.push_output(Output::Frame { revision, frame })?;
            }
            Notice::Event(Event::Invalidated {
                attachment,
                revision,
            }) => {
                self.push_output(Output::Invalidated {
                    attachment,
                    revision,
                })?;
            }
            Notice::Event(Event::Failed { message }) => bail!("{message}"),
        }
        Ok(())
    }

    fn push_output(&mut self, output: Output) -> Result<()> {
        // Replacing an attachment retires its delivery credit as well. Late
        // output cannot require credit from the new attachment.
        if let Some(desired) = &self.desired
            && desired.as_ref().map(|scene| scene.identity.id) != Some(output.attachment())
        {
            return Ok(());
        }
        if let Output::Invalidated { attachment, revision } = &output
            && let Some(Output::Invalidated { revision: previous, .. }) = self.output.iter_mut()
                .find(|item| matches!(item, Output::Invalidated { attachment: previous, .. } if previous == attachment)) {
                    *previous = (*previous).max(*revision);
                    return Ok(());
                }
        ensure!(
            self.output.len() < NOTICE_CAPACITY
                && (!matches!(&output, Output::Frame { .. })
                    || self
                        .output
                        .iter()
                        .filter(|item| matches!(item, Output::Frame { .. }))
                        .count()
                        < FRAME_CAPACITY),
            "unconsumed media output overflow"
        );
        self.output.push_back(output);
        Ok(())
    }

    fn fault<T>(&mut self, message: String) -> Result<T> {
        self.failure.get_or_insert(message);
        self.terminate();
        self.report_fault()
    }

    fn terminate(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        self.commands.take();
        self.output.clear();
        if !self.exited {
            // SAFETY: this supervisor owns the job, which contains only its worker.
            if let Err(error) = unsafe { TerminateJobObject(handle(&self.job), 1) } {
                self.termination_error
                    .get_or_insert_with(|| error.to_string());
                if let Err(error) = self.child.kill() {
                    self.termination_error = Some(format!(
                        "job termination failed; process termination failed: {error}"
                    ));
                }
            }
            if self.child.try_wait().ok().flatten().is_some() {
                self.exited = true;
            }
        }
    }

    fn report_fault<T>(&self) -> Result<T> {
        let failure = self.failure.as_deref().unwrap_or("media worker failed");
        let termination = if self.exited {
            "owned worker exit confirmed"
        } else {
            "owned worker termination requested; exit not yet confirmed"
        };
        if let Some(error) = &self.termination_error {
            bail!("{failure}; {termination}; {error}");
        }
        bail!("{failure}; {termination}")
    }

    /// Graceful close has one deadline. A failed close is followed by a bounded
    /// forced-exit wait. No pipe thread is ever joined while it is still running.
    pub(crate) fn shutdown(&mut self) -> Result<()> {
        if self.shutdown_started {
            return if self.failure.is_some() {
                self.report_fault()
            } else {
                Ok(())
            };
        }
        self.shutdown_started = true;
        self.progress.queued = None;
        if self.failure.is_none() && !self.exited {
            let operation = self.operation()?;
            let deadline = Instant::now() + self.timeout;
            self.progress.stop = Some(Operation {
                id: operation,
                deadline,
            });
            let _ = self.enqueue(Command::Shutdown { operation }, deadline);
            while !(self.exited && self.stop_applied) && self.failure.is_none() {
                let _ = self.poll();
                if self.failure.is_some() || (self.exited && self.stop_applied) {
                    break;
                }
                let remaining = self
                    .deadline()
                    .unwrap_or(deadline)
                    .saturating_duration_since(Instant::now());
                if self.stop_applied {
                    if let Err(error) = wait_process(&self.child, remaining) {
                        let _: Result<()> =
                            self.fault(format!("wait for media worker shutdown: {error:#}"));
                    }
                } else {
                    self.shared.wait(remaining);
                }
            }
        }
        if !self.exited {
            self.terminate();
            match wait_process(&self.child, KILL_TIMEOUT) {
                Ok(true) => {
                    self.exited = true;
                    let _ = self.child.try_wait();
                }
                Ok(false) => {
                    self.termination_error = Some(
                        "worker exit was not confirmed within the forced-termination deadline"
                            .into(),
                    );
                }
                Err(error) => {
                    self.termination_error = Some(format!("confirm worker exit: {error:#}"));
                }
            }
        }
        self.shared.stopping.store(true, Ordering::Release);
        self.commands.take();
        for thread in self.threads.drain(..) {
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
        if self.failure.is_some() {
            self.report_fault()
        } else if !self.exited {
            Err(anyhow!("media worker exit could not be confirmed"))
        } else {
            Ok(())
        }
    }
}

impl Drop for MediaProcess {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            crate::diagnostic!(
                "{}",
                serde_json::json!({"event":"media_process_cleanup_failed","error":format!("{error:#}")})
            );
        }
    }
}

impl Output {
    fn attachment(&self) -> u64 {
        match self {
            Self::Feedback(_, p) => p.header.attachment,
            Self::Frame { frame, .. } => frame.header.attachment,
            Self::Invalidated { attachment, .. } => *attachment,
        }
    }
}

fn handle(value: &impl AsRawHandle) -> HANDLE {
    HANDLE(value.as_raw_handle())
}

fn create_job() -> Result<OwnedHandle> {
    // SAFETY: an unnamed non-inheritable job needs no security attributes.
    let raw =
        unsafe { CreateJobObjectW(None, PCWSTR::null()) }.context("create media worker job")?;
    // SAFETY: CreateJobObjectW returned a newly owned kernel handle.
    let job = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the live job and exact initialized structure/size match this class.
    unsafe {
        SetInformationJobObject(
            handle(&job),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .context("configure media worker job")?;
    Ok(job)
}

fn wait_process(child: &Child, timeout: Duration) -> Result<bool> {
    let millis = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: Child owns a live process handle; the timeout is always finite.
    match unsafe { WaitForSingleObject(handle(child), millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(windows::core::Error::from_thread()).context("wait for media worker process"),
    }
}

fn read_log_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    reader
        .take((MAX_LOG_LINE + 1) as u64)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.len() <= MAX_LOG_LINE,
        "media worker stderr line exceeds 64 KiB"
    );
    if line.is_empty() {
        return Ok(None);
    }
    // Preserve the child's bytes, including CRLF and non-UTF-8 diagnostics.
    // A final unterminated line gets exactly one newline before forwarding.
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    Ok(Some(line))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use anyremote_session::Attachment;

    #[test]
    fn stderr_lines_preserve_bytes_and_have_one_final_newline() {
        let mut reader = std::io::Cursor::new(b"{\"event\":1}\r\n\xffraw\nlast".as_slice());
        assert_eq!(
            read_log_line(&mut reader).unwrap().unwrap(),
            b"{\"event\":1}\r\n"
        );
        assert_eq!(read_log_line(&mut reader).unwrap().unwrap(), b"\xffraw\n");
        assert_eq!(read_log_line(&mut reader).unwrap().unwrap(), b"last\n");
        assert!(read_log_line(&mut reader).unwrap().is_none());
    }

    #[test]
    fn stderr_line_limit_bounds_reads_and_rejects_overlong_lines() {
        let mut reader = std::io::Cursor::new(vec![b'x'; MAX_LOG_LINE * 2]);
        let error = read_log_line(&mut reader).unwrap_err();
        assert!(error.to_string().contains("exceeds 64 KiB"));
        assert_eq!(reader.position(), (MAX_LOG_LINE + 1) as u64);

        let mut boundary = vec![b'x'; MAX_LOG_LINE];
        boundary[MAX_LOG_LINE - 1] = b'\n';
        let mut reader = std::io::Cursor::new(boundary.clone());
        assert_eq!(read_log_line(&mut reader).unwrap().unwrap(), boundary);
    }

    #[test]
    fn unconsumed_busy_bursts_compact_without_discarding_other_events() {
        let mut inbox = Inbox::default();
        let started = Instant::now();
        inbox.push(Notice::Event(Event::Ready), started, OPERATION_TIMEOUT);
        for index in 0..1000 {
            let at = started + Duration::from_millis(index * 2);
            inbox.push(
                Notice::Event(Event::Busy { active: true }),
                at,
                OPERATION_TIMEOUT,
            );
            inbox.push(
                Notice::Event(Event::Busy { active: false }),
                at + Duration::from_millis(1),
                OPERATION_TIMEOUT,
            );
        }
        assert!(inbox.failure.is_none());
        assert_eq!(inbox.notices.len(), 1);
        assert!(matches!(
            inbox.notices.front().unwrap().notice,
            Notice::Event(Event::Ready)
        ));
    }

    #[test]
    fn completed_busy_timeout_is_not_erased_by_compaction() {
        let mut inbox = Inbox::default();
        let started = Instant::now();
        inbox.push(
            Notice::Event(Event::Busy { active: true }),
            started,
            OPERATION_TIMEOUT,
        );
        inbox.push(
            Notice::Event(Event::Busy { active: false }),
            started + OPERATION_TIMEOUT,
            OPERATION_TIMEOUT,
        );
        assert_eq!(
            inbox.failure.as_deref(),
            Some("media worker native media operation timed out")
        );
        // A later short cycle cannot clear the original failure.
        inbox.push(
            Notice::Event(Event::Busy { active: true }),
            started,
            OPERATION_TIMEOUT,
        );
        assert!(inbox.failure.is_some());
    }

    #[test]
    fn consumed_busy_begin_keeps_its_end_notification() {
        let mut inbox = Inbox::default();
        let started = Instant::now();
        inbox.push(
            Notice::Event(Event::Busy { active: true }),
            started,
            OPERATION_TIMEOUT,
        );
        inbox.notices.pop_front();
        inbox.push(
            Notice::Event(Event::Busy { active: false }),
            started + Duration::from_millis(1),
            OPERATION_TIMEOUT,
        );
        assert!(inbox.failure.is_none());
        assert_eq!(inbox.notices.len(), 1);
        assert!(matches!(
            inbox.notices.front().unwrap().notice,
            Notice::Event(Event::Busy { active: false })
        ));
    }

    #[test]
    fn interleaved_events_preserve_busy_order() {
        let mut inbox = Inbox::default();
        let started = Instant::now();
        for event in [
            Event::Busy { active: true },
            Event::Applied { operation: 1 },
            Event::Busy { active: false },
        ] {
            inbox.push(Notice::Event(event), started, OPERATION_TIMEOUT);
        }
        assert!(inbox.failure.is_none());
        assert_eq!(inbox.notices.len(), 3);
        assert!(matches!(
            inbox.notices[0].notice,
            Notice::Event(Event::Busy { active: true })
        ));
        assert!(matches!(
            inbox.notices[1].notice,
            Notice::Event(Event::Applied { operation: 1 })
        ));
        assert!(matches!(
            inbox.notices[2].notice,
            Notice::Event(Event::Busy { active: false })
        ));
    }

    fn test_frame(sequence: u64) -> Box<VideoFrame> {
        Box::new(VideoFrame {
            header: anyremote_session::media::VideoHeader {
                attachment: 1,
                mapping_id: sequence,
                mapping: anyremote_session::media::ViewMapping::Desktop {
                    display_id: 1,
                    revision: 1,
                    bounds: [0, 0, 16, 16],
                    dpi: 96,
                },
                stream_id: 1,
                generation: 1,
                sequence,
                size: [16, 16],
                frame_rate: [60, 1],
                timestamp_100ns: sequence as i64,
                capture_timestamp_100ns: sequence as i64,
                duration_100ns: 1,
                keyframe: sequence == 1,
                codec: anyremote_session::media::VideoCodec::H264,
            },
            h264: vec![0, 0, 1, 0x65],
            alpha: None,
        })
    }

    #[test]
    fn active_pipeline_burst_with_interleaved_notices_fits_inbox_and_overflow_still_faults() {
        let mut inbox = Inbox::default();
        let started = Instant::now();

        for index in 0..ACTIVE_FRAMES {
            let seq = (index + 1) as u64;
            let at = started + Duration::from_millis(seq);
            for notice in [
                Notice::Event(Event::Busy { active: true }),
                Notice::Event(Event::Encoding { attachment: 1 }),
                Notice::Event(Event::Busy { active: false }),
                Notice::Event(Event::Encoded { attachment: 1 }),
                Notice::Event(Event::Busy { active: true }),
                Notice::Event(Event::Frame {
                    revision: 1,
                    frame: test_frame(seq),
                }),
                Notice::Event(Event::Busy { active: false }),
                Notice::Written(seq),
            ] {
                inbox.push(notice, at, OPERATION_TIMEOUT);
            }
        }
        assert!(
            inbox.failure.is_none(),
            "full active in-flight burst must not overflow inbox: {:?}",
            inbox.failure
        );
        assert_eq!(inbox.frames, ACTIVE_FRAMES);

        // Filling up to FRAME_CAPACITY succeeds; exceeding FRAME_CAPACITY faults.
        for extra in (ACTIVE_FRAMES + 1)..=FRAME_CAPACITY {
            inbox.push(
                Notice::Event(Event::Frame {
                    revision: 1,
                    frame: test_frame(extra as u64),
                }),
                started + Duration::from_millis(extra as u64),
                OPERATION_TIMEOUT,
            );
            assert!(inbox.failure.is_none());
        }
        inbox.push(
            Notice::Event(Event::Frame {
                revision: 1,
                frame: test_frame((FRAME_CAPACITY + 1) as u64),
            }),
            started + Duration::from_millis((FRAME_CAPACITY + 1) as u64),
            OPERATION_TIMEOUT,
        );
        assert_eq!(
            inbox.failure.as_deref(),
            Some("media worker event queue overflow")
        );
    }

    fn scene(revision: u64) -> SceneSpec {
        SceneSpec {
            identity: Attachment {
                id: 1,
                connection_id: 1,
                target: anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 1,
                },
            },
            revision,
            capture_epoch: 0,
            source: crate::media_ipc::SceneSource::WindowFamily {
                surfaces: Vec::new(),
                drag_visual: None,
                allow_translation: false,
                preserve_alpha: false,
                video_tier: crate::media_ipc::VideoTier::Active,
            },
        }
    }

    #[test]
    fn scene_updates_coalesce_without_extending_the_first_deadline() {
        let mut progress = Progress::default();
        let first = Instant::now() + OPERATION_TIMEOUT;
        progress.queue(Some(scene(1)), first);
        progress.queue(None, first + OPERATION_TIMEOUT);
        progress.queue(Some(scene(3)), first + OPERATION_TIMEOUT * 2);
        let queued = progress.queued.as_ref().unwrap();
        assert_eq!(queued.scene.as_ref().unwrap().revision, 3);
        assert_eq!(queued.deadline, first);
        assert_eq!(progress.expired(first), Some("queued configuration"));
    }

    // These workers exercise real anonymous pipes and Job termination, but have
    // no WGC, windows, input, credentials, or public executable test switches.
    // PowerShell initialization is fixture setup, not the native worker's
    // startup-performance contract or the operation under test. Keep one
    // absolute setup bound; only a real Ready event ends this phase.
    const FIXTURE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

    pub(super) fn worker(mode: &str) -> MediaProcess {
        let script = r#"
$ErrorActionPreference = 'Stop'
$source = [Console]::OpenStandardInput()
$sink = [Console]::OpenStandardOutput()
function Send-Event([string] $json) {
    $bytes = [Text.Encoding]::UTF8.GetBytes($json)
    $size = [BitConverter]::GetBytes([uint32]$bytes.Length)
    $sink.Write($size, 0, 4)
    $sink.Write($bytes, 0, $bytes.Length)
    $sink.Flush()
}
function Read-Command([IO.Stream] $inputStream = $source) {
    $size = New-Object byte[] 4
    $offset = 0
    while ($offset -lt 4) {
        $read = $inputStream.Read($size, $offset, 4 - $offset)
        if ($read -eq 0) { return $null }
        $offset += $read
    }
    $bytes = New-Object byte[] ([BitConverter]::ToUInt32($size, 0))
    $offset = 0
    while ($offset -lt $bytes.Length) {
        $read = $inputStream.Read($bytes, $offset, $bytes.Length - $offset)
        if ($read -eq 0) { throw 'truncated command' }
        $offset += $read
    }
    return ([Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json)
}
function Write-DiagnosticBurst {
    if ($env:ANYREMOTE_PRIVATE_TEST_MODE -ne 'stderr_burst') { return }
    $diagnostics = [Console]::OpenStandardError()
    $line = [Text.Encoding]::UTF8.GetBytes(('x' * 4095) + "`n")
    for ($index = 0; $index -lt 64; $index++) {
        $diagnostics.Write($line, 0, $line.Length)
    }
    $diagnostics.Flush()
}
if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'stall_startup') { [Threading.Thread]::Sleep(-1) }
# Complete the fixture's first parser/module initialization before Ready. This
# uses the identical framing/parser; it is not a command sent by the supervisor.
$setupJson = if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'invalid_protocol_setup') { '{bad' } else { '{"Shutdown":{"operation":0}}' }
$setupBytes = [Text.Encoding]::UTF8.GetBytes($setupJson)
$setup = [IO.MemoryStream]::new()
try {
    $setup.Write([BitConverter]::GetBytes([uint32]$setupBytes.Length), 0, 4)
    $setup.Write($setupBytes, 0, $setupBytes.Length)
    $setup.Position = 0
    $parsed = Read-Command $setup
    if ($parsed.Shutdown.operation -ne 0) { throw 'fixture protocol initialization failed' }
} finally { $setup.Dispose() }
Send-Event '"Ready"'
if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'exit') { exit 0 }
$credits = 0
$captureEpoch = 0
while ($null -ne ($request = Read-Command)) {
    if ($null -ne $request.Configure) {
        if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'stall_config') { [Threading.Thread]::Sleep(-1) }
        Write-DiagnosticBurst
        Send-Event ('{"Applied":{"operation":' + $request.Configure.operation + '}}')
        if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'barrier_credit' -and $null -ne $request.Configure.scene) {
            $captureEpoch = $request.Configure.scene.capture_epoch
            Send-Event ('{"Invalidated":{"attachment":1,"revision":' + (100 + $captureEpoch) + '}}')
        }
    } elseif ($null -ne $request.Credit -and $env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'barrier_credit') {
        $credits++
        if ($credits -ne 1 -or $request.Credit.attachment -ne 1 -or $request.Credit.delivered -ne $false) {
            throw 'expected exactly one discarded-picture credit for attachment 1'
        }
        Send-Event '{"Invalidated":{"attachment":1,"revision":1}}'
    } elseif ($null -ne $request.Shutdown) {
        if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'stall_shutdown') { [Threading.Thread]::Sleep(-1) }
        Write-DiagnosticBurst
        if ($env:ANYREMOTE_PRIVATE_TEST_MODE -eq 'barrier_credit' -and ($credits -ne 1 -or $captureEpoch -lt 2)) {
            throw 'missing discarded-picture credit or capture invalidation'
        }
        Send-Event ('{"Applied":{"operation":' + $request.Shutdown.operation + '}}')
        exit 0
    }
}
"#;
        let path = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let mut command = ProcessCommand::new(path);
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        command.env("ANYREMOTE_PRIVATE_TEST_MODE", mode);
        let mut process = MediaProcess::spawn(command, 0, 0, OPERATION_TIMEOUT, None).unwrap();
        // Extend only the test fixture's initial deadline from the original
        // pre-spawn instant. No reset on wakes, and no operation/reader timeout
        // changes: production startup remains OPERATION_TIMEOUT.
        *process.progress.startup.as_mut().unwrap() += FIXTURE_STARTUP_TIMEOUT - OPERATION_TIMEOUT;
        process
    }

    pub(super) fn ready(process: &mut MediaProcess) {
        loop {
            process.poll().unwrap();
            if process.ready {
                return;
            }
            let remaining = process
                .deadline()
                .unwrap()
                .saturating_duration_since(Instant::now());
            process.shared.wait(remaining);
        }
    }

    pub(crate) fn closed_stderr_worker_lifecycle() {
        // Called only inside the Host test subprocess after its parent has
        // closed stderr. Both 256-KiB bursts precede the corresponding Applied
        // receipt, proving the production reader kept draining a bounded pipe.
        let mut process = worker("stderr_burst");
        ready(&mut process);
        let configure_deadline = Instant::now() + OPERATION_TIMEOUT;
        process.set_scene(None).unwrap();
        loop {
            process.poll().unwrap();
            if process.progress.configure.is_none() && process.writes.is_empty() {
                break;
            }
            let remaining = configure_deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "stderr-burst worker did not acknowledge Configure before its fixed deadline"
            );
            process.shared.wait(remaining);
        }
        // Applied and stderr use independent pipes. Wait for actual reader
        // counts before asking for Shutdown; an unknown/misspelled worker mode
        // that silently emits no bytes can no longer satisfy this test.
        assert_stderr_reads(&process.shared, (256 * 1024, 64), configure_deadline);
        let shutdown_deadline = Instant::now() + OPERATION_TIMEOUT;
        process.shutdown().unwrap();
        assert_stderr_reads(&process.shared, (512 * 1024, 128), shutdown_deadline);
        assert!(process.stop_applied && process.exited);
        assert!(process.failure.is_none());
        assert!(process.termination_error.is_none());
        assert!(process.child.try_wait().unwrap().unwrap().success());
    }

    fn assert_stderr_reads(shared: &Shared, expected: (usize, usize), deadline: Instant) {
        let mut reads = shared.stderr_reads.lock().unwrap();
        while reads.0 < expected.0 || reads.1 < expected.1 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "stderr reader missed the fixed deadline: read {reads:?} bytes/lines, expected {expected:?}"
            );
            (reads, _) = shared
                .stderr_read_changed
                .wait_timeout(reads, remaining)
                .unwrap();
        }
        assert_eq!(*reads, expected, "unexpected stderr burst bytes/lines");
    }

    #[test]
    fn idle_worker_has_no_frame_timeout_and_graceful_exit_is_confirmed() {
        let mut process = worker("normal");
        ready(&mut process);
        assert!(process.deadline().is_none());
        let started = Instant::now();
        let result = process.shutdown();
        assert!(
            result.is_ok(),
            "graceful shutdown: {result:?}; elapsed={:?}, stop_applied={}, output_closed={}, exited={}, writes_pending={}",
            started.elapsed(),
            process.stop_applied,
            process.output_closed,
            process.exited,
            process.writes.len()
        );
        assert!(process.exited);
        assert!(process.stop_applied);
        assert!(process.child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn busy_and_encoder_deadlines_are_independent_and_do_not_slide() {
        // These are actor-side stamped notices, not events emitted by the
        // PowerShell fixture. Exercise the production state directly; real
        // graceful and forced child exits have separate tests.
        let mut progress = Progress::default();
        let start = Instant::now();
        progress.set_busy(true, start, OPERATION_TIMEOUT);
        progress
            .begin_encoding(1, start + Duration::from_secs(1), OPERATION_TIMEOUT)
            .unwrap();
        progress.set_busy(true, start + Duration::from_secs(2), OPERATION_TIMEOUT);
        progress
            .begin_encoding(1, start + Duration::from_secs(3), OPERATION_TIMEOUT)
            .unwrap();
        assert_eq!(progress.busy, Some(start + OPERATION_TIMEOUT));
        assert_eq!(
            progress.encoding,
            Some((1, start + OPERATION_TIMEOUT + Duration::from_secs(1)))
        );
        assert_eq!(progress.deadline(), Some(start + OPERATION_TIMEOUT));
        assert_eq!(
            progress.expired(start + OPERATION_TIMEOUT),
            Some("native media operation")
        );
        progress.set_busy(false, start, OPERATION_TIMEOUT);
        assert_eq!(
            progress.deadline(),
            Some(start + OPERATION_TIMEOUT + Duration::from_secs(1))
        );
        assert_eq!(progress.expired(start + OPERATION_TIMEOUT), None);
        assert_eq!(
            progress.expired(start + OPERATION_TIMEOUT + Duration::from_secs(1)),
            Some("encoding")
        );
        progress.end_encoding(1).unwrap();
        assert!(progress.deadline().is_none());
    }

    #[test]
    fn encoder_attachment_mismatch_preserves_the_original_deadline() {
        let mut progress = Progress::default();
        let start = Instant::now();
        progress
            .begin_encoding(1, start, OPERATION_TIMEOUT)
            .unwrap();
        assert!(
            progress
                .begin_encoding(2, start, OPERATION_TIMEOUT)
                .is_err()
        );
        assert!(progress.end_encoding(2).is_err());
        assert_eq!(progress.encoding, Some((1, start + OPERATION_TIMEOUT)));
        progress.end_encoding(1).unwrap();
        assert!(progress.deadline().is_none());
    }

    #[test]
    fn expired_configuration_is_sticky_and_forced_worker_exit_is_confirmed() {
        let mut process = worker("stall_config");
        ready(&mut process);
        let original_pid = process.child.id();
        process.set_scene(Some(scene(1))).unwrap();
        let first_operation = process.progress.configure.as_ref().unwrap().id;
        process.set_scene(Some(scene(2))).unwrap();
        process.set_scene(Some(scene(3))).unwrap();
        assert_eq!(
            process.progress.configure.as_ref().unwrap().id,
            first_operation
        );
        assert_eq!(
            process
                .progress
                .queued
                .as_ref()
                .unwrap()
                .scene
                .as_ref()
                .unwrap()
                .revision,
            3
        );
        process.progress.configure.as_mut().unwrap().deadline = Instant::now();
        assert!(process.take().is_err());
        let failure = process.failure.clone();
        assert!(process.set_scene(None).is_err());
        assert!(process.request_keyframe(1).is_err());
        assert_eq!(process.failure, failure);
        assert_eq!(process.child.id(), original_pid);
        assert!(
            process
                .shutdown()
                .unwrap_err()
                .to_string()
                .contains("exit confirmed")
        );
        assert!(process.exited);
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn missing_or_late_ready_is_a_sticky_startup_failure_with_confirmed_owned_exit() {
        for late_ready in [false, true] {
            let mut process = worker("stall_startup");
            let original_pid = process.child.id();
            process.progress.startup = Some(Instant::now());
            if late_ready {
                // A receipt stamped after the fixed cutoff must not clear it.
                // The real child deliberately never sends Ready in this mode.
                process.shared.push(Notice::Event(Event::Ready));
            }
            let error = process.poll().unwrap_err().to_string();
            assert!(error.contains("startup timed out"), "{error}");
            assert!(!process.ready);
            assert!(!process.shutdown_started);
            let failure = process.failure.clone();
            assert!(process.poll().is_err());
            assert!(process.set_scene(None).is_err());
            assert_eq!(process.failure, failure);
            assert_eq!(process.child.id(), original_pid);
            let error = process.shutdown().unwrap_err().to_string();
            assert!(error.contains("startup timed out"), "{error}");
            assert!(error.contains("exit confirmed"), "{error}");
            assert!(process.exited);
            assert!(process.child.try_wait().unwrap().is_some());
        }
    }

    #[test]
    fn protocol_initialization_failure_never_publishes_ready() {
        let mut process = worker("invalid_protocol_setup");
        let deadline = process.progress.startup.unwrap();
        assert!(
            wait_process(
                &process.child,
                deadline.saturating_duration_since(Instant::now())
            )
            .unwrap(),
            "fixture parser failure did not exit before its setup deadline"
        );
        assert!(!process.child.try_wait().unwrap().unwrap().success());
        assert!(process.poll().is_err());
        assert!(!process.ready, "failed parser setup must not publish Ready");
        assert!(process.shutdown().is_err());
        assert!(process.exited);
    }

    #[test]
    fn blocked_shutdown_has_a_bounded_forced_exit() {
        let mut process = worker("stall_shutdown");
        let original_pid = process.child.id();
        ready(&mut process);
        assert!(process.progress.startup.is_none());
        assert!(process.child.try_wait().unwrap().is_none());
        process.timeout = Duration::from_millis(100);
        let started = Instant::now();
        let error = process.shutdown().unwrap_err().to_string();
        assert!(error.contains("shutdown timed out"), "{error}");
        assert!(error.contains("exit confirmed"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!process.stop_applied);
        assert!(process.exited);
        assert_eq!(process.child.id(), original_pid);
        assert!(process.child.try_wait().unwrap().is_some());
    }

    #[test]
    fn unexpected_clean_exit_is_still_a_sticky_failure() {
        let mut process = worker("exit");
        let original_pid = process.child.id();
        let end = process.progress.startup.unwrap();
        // The pipe can close before the process handle signals. Establish the
        // original child's natural exit first; otherwise poll's correct EOF
        // containment could terminate it before PowerShell finishes exiting.
        assert!(
            wait_process(
                &process.child,
                end.saturating_duration_since(Instant::now())
            )
            .unwrap(),
            "fixture did not exit within its setup deadline"
        );
        assert!(process.child.try_wait().unwrap().unwrap().success());
        assert!(process.poll().is_err());
        let failure = process.failure.clone().unwrap();
        // Either the pipe reader or process handle can report this real clean
        // exit first. A fixture startup timeout is not this test's success.
        assert!(
            failure == "media worker protocol: worker closed its output pipe"
                || failure.starts_with("media worker exited unexpectedly: "),
            "{failure}"
        );
        assert!(process.poll().is_err());
        assert_eq!(process.failure.as_deref(), Some(failure.as_str()));
        assert!(process.shutdown().is_err());
        assert!(process.exited);
        assert_eq!(process.child.id(), original_pid);
        assert!(process.child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn dirty_flag_tracks_pending_notices_and_clears_after_poll() {
        let mut process = worker("normal");
        ready(&mut process);
        assert!(!process.has_pending_work());
        process.shared.push_write_complete(1, false);
        assert!(process.has_pending_work());
        // Pushing an unexpected write serial faults cleanly when polled, proving
        // non-urgent write completions are still observed on the next poll.
        assert!(process.poll().is_err());
        assert!(!process.has_pending_work());
        assert!(process.shutdown().is_err());
    }
}
