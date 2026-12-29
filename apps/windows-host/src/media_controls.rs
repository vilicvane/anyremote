//! Event-driven WinRT System Media Transport Controls (SMTC) observer and
//! transport invoker for remote taskbar preview buttons.
//!
//! Design invariants:
//! - Runs on a dedicated MTA worker thread integrated with `Runtime`'s wait loop
//!   via Win32 auto-reset event handles (`INFINITE` wait when idle).
//! - Uses `GlobalSystemMediaTransportControlsSessionManager::SessionsChanged`
//!   and per-session `PlaybackInfoChanged` callbacks (zero polling timers, zero
//!   DLL injection, works for already-running 32-bit/64-bit Win32 & UWP apps).
//! - Matches SMTC `SourceAppUserModelId` values generically against authorized
//!   catalog windows via Windows taskbar grouping tokens and executable names.

use crate::{app_identity::taskbar_group_id, native::ProcessLease};
use anyhow::{Context, Result};
use anyremote_session::{MediaControlAction, RequestId, WindowMediaControls};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use windows::{
    Foundation::TypedEventHandler,
    Media::Control::{
        GlobalSystemMediaTransportControlsSession,
        GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
        PlaybackInfoChangedEventArgs, SessionsChangedEventArgs,
    },
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            Threading::{
                CreateEventW, INFINITE, PROCESS_NAME_WIN32, QueryFullProcessImageNameW, SetEvent,
                WaitForSingleObject,
            },
        },
    },
    core::PWSTR,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RawMediaSession {
    pub source_aumid: String,
    pub playing: bool,
    pub can_previous: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
    pub title: Option<String>,
    pub artist: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct WindowMatchCandidate {
    pub window_id: u64,
    pub app_group_id: Option<String>,
    pub app_name: Option<String>,
    pub exe_filename: Option<String>,
}

pub(crate) enum MediaControlsOutcome {
    WatchSet {
        connection: u64,
        request_id: RequestId,
        enabled: bool,
        available: bool,
        sessions: Vec<RawMediaSession>,
    },
    SessionsChanged {
        connections: Vec<u64>,
        sessions: Vec<RawMediaSession>,
    },
    Invoked {
        connection: u64,
        request_id: RequestId,
        window_id: u64,
        action: MediaControlAction,
        error: Option<String>,
    },
}

enum WorkerCommand {
    SetAllowed(bool),
    SetWatch {
        connection: u64,
        request_id: RequestId,
        enabled: bool,
    },
    Invoke {
        connection: u64,
        request_id: RequestId,
        window_id: u64,
        source_aumid: String,
        action: MediaControlAction,
    },
    Disconnect(u64),
    Shutdown,
}

struct Shared {
    commands: VecDeque<WorkerCommand>,
    outcomes: VecDeque<MediaControlsOutcome>,
}

struct SendableEvent(isize);
// SAFETY: Win32 event handles are kernel objects valid across threads while owned by MediaControlsHost.
unsafe impl Send for SendableEvent {}
impl SendableEvent {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
    fn signal(&self) {
        // SAFETY: handle stays valid until the worker thread exits before MediaControlsHost drops.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

pub(crate) struct MediaControlsHost {
    shared: Arc<Mutex<Shared>>,
    wake_event: Arc<OwnedHandle>,
    reply_event: OwnedHandle,
    allowed: std::cell::Cell<bool>,
    worker: Option<JoinHandle<()>>,
    last_sessions: Vec<RawMediaSession>,
    watchers: BTreeSet<u64>,
    published: Vec<WindowMediaControls>,
    window_aumids: HashMap<u64, String>,
}

impl MediaControlsHost {
    pub(crate) fn new(initial_allowed: bool) -> Result<Self> {
        let wake_event = Arc::new(create_auto_reset_event()?);
        let reply_event = create_auto_reset_event()?;
        let shared = Arc::new(Mutex::new(Shared {
            commands: VecDeque::new(),
            outcomes: VecDeque::new(),
        }));
        let worker_shared = Arc::clone(&shared);
        let worker_wake = Arc::clone(&wake_event);
        let worker_reply = SendableEvent(reply_event.as_raw_handle() as isize);
        let worker = thread::Builder::new()
            .name("anyremote-media-controls".into())
            .spawn(move || {
                run_worker(worker_shared, worker_wake, worker_reply, initial_allowed);
            })
            .context("spawn SMTC media controls worker thread")?;
        Ok(Self {
            shared,
            wake_event,
            reply_event,
            allowed: std::cell::Cell::new(initial_allowed),
            worker: Some(worker),
            last_sessions: Vec::new(),
            watchers: BTreeSet::new(),
            published: Vec::new(),
            window_aumids: HashMap::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn inert() -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared {
                commands: VecDeque::new(),
                outcomes: VecDeque::new(),
            })),
            wake_event: Arc::new(create_auto_reset_event()?),
            reply_event: create_auto_reset_event()?,
            allowed: std::cell::Cell::new(false),
            worker: None,
            last_sessions: Vec::new(),
            watchers: BTreeSet::new(),
            published: Vec::new(),
            window_aumids: HashMap::new(),
        })
    }

    pub(crate) fn event(&self) -> HANDLE {
        HANDLE(self.reply_event.as_raw_handle())
    }

    pub(crate) fn sync_allowed(&self, allowed: bool) {
        if self.allowed.replace(allowed) != allowed {
            self.enqueue(WorkerCommand::SetAllowed(allowed));
        }
    }

    pub(crate) fn set_watch(&mut self, connection: u64, request_id: RequestId, enabled: bool) {
        if enabled {
            self.watchers.insert(connection);
        } else {
            self.watchers.remove(&connection);
        }
        self.enqueue(WorkerCommand::SetWatch {
            connection,
            request_id,
            enabled,
        });
    }

    pub(crate) fn invoke(
        &self,
        connection: u64,
        request_id: RequestId,
        window_id: u64,
        action: MediaControlAction,
    ) -> Result<()> {
        let source_aumid = self
            .window_aumids
            .get(&window_id)
            .cloned()
            .context("window has no active media controls")?;
        self.enqueue(WorkerCommand::Invoke {
            connection,
            request_id,
            window_id,
            source_aumid,
            action,
        });
        Ok(())
    }

    pub(crate) fn disconnect(&mut self, connection: u64) {
        self.watchers.remove(&connection);
        self.enqueue(WorkerCommand::Disconnect(connection));
    }

    pub(crate) fn drain(&self) -> Vec<MediaControlsOutcome> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcomes.drain(..).collect()
    }

    pub(crate) fn update_sessions(&mut self, sessions: Vec<RawMediaSession>) {
        self.last_sessions = sessions;
    }

    pub(crate) fn has_watchers(&self) -> bool {
        !self.watchers.is_empty()
    }

    pub(crate) fn watchers(&self) -> Vec<u64> {
        self.watchers.iter().copied().collect()
    }

    /// Recomputes window-level controls against the current catalog.
    /// Returns `Some(controls)` when the published snapshot changed.
    pub(crate) fn reconcile_windows(
        &mut self,
        candidates: &[WindowMatchCandidate],
    ) -> Option<Vec<WindowMediaControls>> {
        let (controls, aumids) = resolve_window_controls(&self.last_sessions, candidates);
        self.window_aumids = aumids;
        if controls != self.published {
            self.published = controls.clone();
            Some(controls)
        } else {
            None
        }
    }

    /// Resolves current controls for a newly subscribed watcher without
    /// suppressing change detection for other connections.
    pub(crate) fn current_for_windows(
        &mut self,
        candidates: &[WindowMatchCandidate],
    ) -> Vec<WindowMediaControls> {
        let (controls, aumids) = resolve_window_controls(&self.last_sessions, candidates);
        self.window_aumids = aumids;
        self.published = controls.clone();
        controls
    }

    fn enqueue(&self, command: WorkerCommand) {
        if self.worker.is_none() {
            return;
        }
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.push_back(command);
        }
        // SAFETY: wake_event is owned by Self until after worker joins.
        unsafe {
            let _ = SetEvent(HANDLE(self.wake_event.as_raw_handle()));
        }
    }
}

impl Drop for MediaControlsHost {
    fn drop(&mut self) {
        self.enqueue(WorkerCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Reads the executable basename (e.g. `"QQMusic.exe"`) for a live process ID.
pub(crate) fn process_exe_filename(pid: u32) -> Option<String> {
    let lease = ProcessLease::open(pid).ok()?;
    let mut buffer = [0u16; 512];
    let mut length = buffer.len() as u32;
    // SAFETY: valid process handle and writable UTF-16 buffer.
    unsafe {
        QueryFullProcessImageNameW(
            lease.handle(),
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
        .ok()?;
    }
    let path = String::from_utf16(&buffer[..length as usize]).ok()?;
    Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

fn aumid_exe_basename(aumid: &str) -> Option<&str> {
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tail = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let lower_ends_exe = tail.len() > 4 && tail[tail.len() - 4..].eq_ignore_ascii_case(".exe");
    lower_ends_exe.then_some(tail)
}

fn strip_exe_suffix(name: &str) -> &str {
    if name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

fn session_matches_window(
    session: &RawMediaSession,
    session_group_id: Option<&str>,
    window: &WindowMatchCandidate,
) -> bool {
    // 1. Exact Windows taskbar group token match (explicit AUMID / packaged UWP / Chrome / Edge).
    if let (Some(sg), Some(wg)) = (session_group_id, window.app_group_id.as_deref())
        && sg == wg
    {
        return true;
    }
    // 2. Executable filename match (handles classic 32-bit/64-bit Win32 apps like QQMusic.exe
    //    and KnownFolder AUMIDs like `{GUID}\App\foo.exe`).
    if let (Some(aumid_exe), Some(win_exe)) = (
        aumid_exe_basename(&session.source_aumid),
        window.exe_filename.as_deref(),
    ) && aumid_exe.eq_ignore_ascii_case(win_exe)
    {
        return true;
    }
    // 3. Fallback stem match (e.g. AUMID="Chrome" vs exe="chrome.exe" when window has no PKEY AUMID).
    let aumid_stem = strip_exe_suffix(session.source_aumid.trim());
    if !aumid_stem.is_empty() && !aumid_stem.contains('!') && !aumid_stem.contains('\\') {
        if let Some(win_exe) = window.exe_filename.as_deref()
            && strip_exe_suffix(win_exe).eq_ignore_ascii_case(aumid_stem)
        {
            return true;
        }
        if let Some(app_name) = window.app_name.as_deref()
            && app_name.eq_ignore_ascii_case(aumid_stem)
        {
            return true;
        }
    }
    false
}

/// Maps active SMTC sessions to live authorized catalog windows.
pub(crate) fn resolve_window_controls(
    sessions: &[RawMediaSession],
    candidates: &[WindowMatchCandidate],
) -> (Vec<WindowMediaControls>, HashMap<u64, String>) {
    let mut controls = Vec::new();
    let mut aumids = HashMap::new();
    let mut seen_windows = BTreeSet::new();

    for session in sessions {
        if !session.can_previous && !session.can_play_pause && !session.can_next {
            continue;
        }
        let session_group = taskbar_group_id(Some(&session.source_aumid), None, None);
        for candidate in candidates {
            if controls.len() >= 64 {
                break;
            }
            if candidate.window_id == 0 || seen_windows.contains(&candidate.window_id) {
                continue;
            }
            if session_matches_window(session, session_group.as_deref(), candidate) {
                seen_windows.insert(candidate.window_id);
                aumids.insert(candidate.window_id, session.source_aumid.clone());
                controls.push(WindowMediaControls {
                    window_id: candidate.window_id,
                    playing: session.playing,
                    can_previous: session.can_previous,
                    can_play_pause: session.can_play_pause,
                    can_next: session.can_next,
                    title: session.title.clone(),
                    artist: session.artist.clone(),
                });
            }
        }
    }
    controls.sort_unstable_by_key(|item| item.window_id);
    (controls, aumids)
}

fn create_auto_reset_event() -> Result<OwnedHandle> {
    // SAFETY: unnamed auto-reset event initially non-signaled; owned by RAII wrapper.
    let raw = unsafe { CreateEventW(None, false, false, None) }.context("create Win32 event")?;
    // SAFETY: raw handle is freshly created and uniquely owned.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

struct BoundSession {
    session: GlobalSystemMediaTransportControlsSession,
    playback_token: i64,
    media_props_token: Option<i64>,
}

impl Drop for BoundSession {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.playback_token);
        if let Some(token) = self.media_props_token {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
    }
}

fn sanitize_media_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('\0', "");
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(128).collect())
}

struct ManagerState {
    manager: GlobalSystemMediaTransportControlsSessionManager,
    sessions_token: i64,
    bound_sessions: Vec<BoundSession>,
}

impl Drop for ManagerState {
    fn drop(&mut self) {
        self.bound_sessions.clear();
        let _ = self.manager.RemoveSessionsChanged(self.sessions_token);
    }
}

fn read_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    wake: &Arc<OwnedHandle>,
    bound: &mut Vec<BoundSession>,
) -> Vec<RawMediaSession> {
    bound.clear();
    let Ok(list) = manager.GetSessions() else {
        return Vec::new();
    };
    let mut results = Vec::new();
    let count = list.Size().unwrap_or(0);
    for idx in 0..count {
        let Ok(session) = list.GetAt(idx) else {
            continue;
        };
        let wake_clone = Arc::clone(wake);
        let handler = TypedEventHandler::<
            GlobalSystemMediaTransportControlsSession,
            PlaybackInfoChangedEventArgs,
        >::new(move |_, _| {
            // SAFETY: wake_clone retains the Win32 event handle alive for callback lifetime.
            unsafe {
                let _ = SetEvent(HANDLE(wake_clone.as_raw_handle()));
            }
            Ok(())
        });
        if let Ok(token) = session.PlaybackInfoChanged(&handler) {
            let wake_props = Arc::clone(wake);
            let props_handler = TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                MediaPropertiesChangedEventArgs,
            >::new(move |_, _| {
                // SAFETY: wake_props retains the Win32 event handle alive for callback lifetime.
                unsafe {
                    let _ = SetEvent(HANDLE(wake_props.as_raw_handle()));
                }
                Ok(())
            });
            let media_props_token = session.MediaPropertiesChanged(&props_handler).ok();
            bound.push(BoundSession {
                session: session.clone(),
                playback_token: token,
                media_props_token,
            });
        }
        let Ok(aumid) = session.SourceAppUserModelId() else {
            continue;
        };
        let aumid_str = aumid.to_string();
        if aumid_str.trim().is_empty() {
            continue;
        }
        let Ok(info) = session.GetPlaybackInfo() else {
            continue;
        };
        let Ok(status) = info.PlaybackStatus() else {
            continue;
        };
        if status != GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
            && status != GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused
        {
            continue;
        }
        let Ok(controls) = info.Controls() else {
            continue;
        };
        let can_previous = controls.IsPreviousEnabled().unwrap_or(false);
        let can_play = controls.IsPlayEnabled().unwrap_or(false);
        let can_pause = controls.IsPauseEnabled().unwrap_or(false);
        let can_toggle = controls.IsPlayPauseToggleEnabled().unwrap_or(false);
        let can_play_pause = can_toggle || can_play || can_pause;
        let can_next = controls.IsNextEnabled().unwrap_or(false);
        if !can_previous && !can_play_pause && !can_next {
            continue;
        }
        let (title, artist) = session
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(|op| op.join().ok())
            .map(|props| {
                let title = props
                    .Title()
                    .ok()
                    .and_then(|s| sanitize_media_text(&s.to_string()));
                let artist = props
                    .Artist()
                    .ok()
                    .and_then(|s| sanitize_media_text(&s.to_string()));
                (title, artist)
            })
            .unwrap_or((None, None));
        results.push(RawMediaSession {
            source_aumid: aumid_str,
            playing: status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing,
            can_previous,
            can_play_pause,
            can_next,
            title,
            artist,
        });
    }
    results
}

fn invoke_session_action(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    source_aumid: &str,
    action: MediaControlAction,
) -> Result<()> {
    let list = manager
        .GetSessions()
        .context("enumerate active SMTC sessions")?;
    let count = list.Size().unwrap_or(0);
    for idx in 0..count {
        let Ok(session) = list.GetAt(idx) else {
            continue;
        };
        let Ok(aumid) = session.SourceAppUserModelId() else {
            continue;
        };
        if !aumid.to_string().eq_ignore_ascii_case(source_aumid) {
            continue;
        }
        match action {
            MediaControlAction::Previous => {
                session
                    .TrySkipPreviousAsync()
                    .context("request SMTC skip previous")?
                    .join()
                    .context("execute SMTC skip previous")?;
            }
            MediaControlAction::Next => {
                session
                    .TrySkipNextAsync()
                    .context("request SMTC skip next")?
                    .join()
                    .context("execute SMTC skip next")?;
            }
            MediaControlAction::Play => {
                let played = session
                    .TryPlayAsync()
                    .ok()
                    .and_then(|op| op.join().ok())
                    .unwrap_or(false);
                if !played {
                    let is_playing = session
                        .GetPlaybackInfo()
                        .ok()
                        .and_then(|info| info.PlaybackStatus().ok())
                        .is_some_and(|s| {
                            s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        });
                    if !is_playing {
                        let _ = session
                            .TryTogglePlayPauseAsync()
                            .ok()
                            .and_then(|op| op.join().ok());
                    }
                }
            }
            MediaControlAction::Pause => {
                let paused = session
                    .TryPauseAsync()
                    .ok()
                    .and_then(|op| op.join().ok())
                    .unwrap_or(false);
                if !paused {
                    let is_playing = session
                        .GetPlaybackInfo()
                        .ok()
                        .and_then(|info| info.PlaybackStatus().ok())
                        .is_some_and(|s| {
                            s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        });
                    if is_playing {
                        let _ = session
                            .TryTogglePlayPauseAsync()
                            .ok()
                            .and_then(|op| op.join().ok());
                    }
                }
            }
            MediaControlAction::Stop => {
                let stopped = session
                    .TryStopAsync()
                    .ok()
                    .and_then(|op| op.join().ok())
                    .unwrap_or(false);
                if !stopped {
                    let _ = session.TryPauseAsync().ok().and_then(|op| op.join().ok());
                }
            }
            MediaControlAction::PlayPause => {
                let toggled = session
                    .TryTogglePlayPauseAsync()
                    .ok()
                    .and_then(|op| op.join().ok())
                    .unwrap_or(false);
                if !toggled {
                    let is_playing = session
                        .GetPlaybackInfo()
                        .ok()
                        .and_then(|info| info.PlaybackStatus().ok())
                        .is_some_and(|s| {
                            s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        });
                    if is_playing {
                        session
                            .TryPauseAsync()
                            .context("request SMTC pause")?
                            .join()
                            .context("execute SMTC pause")?;
                    } else {
                        session
                            .TryPlayAsync()
                            .context("request SMTC play")?
                            .join()
                            .context("execute SMTC play")?;
                    }
                }
            }
        }
        return Ok(());
    }
    anyhow::bail!("SMTC session for {source_aumid} is no longer active");
}

fn init_manager(wake: &Arc<OwnedHandle>) -> Result<ManagerState> {
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .context("request SMTC session manager")?
        .join()
        .context("open SMTC session manager")?;
    let wake_clone = Arc::clone(wake);
    let handler = TypedEventHandler::<
        GlobalSystemMediaTransportControlsSessionManager,
        SessionsChangedEventArgs,
    >::new(move |_, _| {
        // SAFETY: wake_clone retains the Win32 event handle alive for callback lifetime.
        unsafe {
            let _ = SetEvent(HANDLE(wake_clone.as_raw_handle()));
        }
        Ok(())
    });
    let sessions_token = manager
        .SessionsChanged(&handler)
        .context("subscribe SMTC SessionsChanged")?;
    Ok(ManagerState {
        manager,
        sessions_token,
        bound_sessions: Vec::new(),
    })
}

fn run_worker(
    shared: Arc<Mutex<Shared>>,
    wake: Arc<OwnedHandle>,
    reply: SendableEvent,
    mut allowed: bool,
) {
    // SAFETY: dedicated MTA worker thread balanced by CoUninitialize before return.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let mut watchers: BTreeSet<u64> = BTreeSet::new();
    let mut manager: Option<ManagerState> = None;
    let mut last_sessions: Vec<RawMediaSession> = Vec::new();
    let mut shutdown = false;

    let push_outcome = |outcome: MediaControlsOutcome| {
        {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.outcomes.push_back(outcome);
        }
        reply.signal();
    };

    loop {
        let commands: Vec<WorkerCommand> = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.drain(..).collect()
        };
        for cmd in commands {
            match cmd {
                WorkerCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
                WorkerCommand::SetAllowed(next) => {
                    allowed = next;
                    if !allowed {
                        manager = None;
                        if !last_sessions.is_empty() {
                            last_sessions.clear();
                            if !watchers.is_empty() {
                                push_outcome(MediaControlsOutcome::SessionsChanged {
                                    connections: watchers.iter().copied().collect(),
                                    sessions: Vec::new(),
                                });
                            }
                        }
                    }
                }
                WorkerCommand::Disconnect(conn) => {
                    watchers.remove(&conn);
                    if watchers.is_empty() {
                        manager = None;
                        last_sessions.clear();
                    }
                }
                WorkerCommand::SetWatch {
                    connection,
                    request_id,
                    enabled,
                } => {
                    if enabled {
                        watchers.insert(connection);
                        if allowed && manager.is_none() {
                            match init_manager(&wake) {
                                Ok(state) => manager = Some(state),
                                Err(error) => {
                                    crate::diagnostic!("SMTC manager unavailable: {error:#}");
                                }
                            }
                        }
                        let sessions = if allowed && let Some(state) = &mut manager {
                            let s = read_sessions(&state.manager, &wake, &mut state.bound_sessions);
                            last_sessions = s.clone();
                            s
                        } else {
                            Vec::new()
                        };
                        push_outcome(MediaControlsOutcome::WatchSet {
                            connection,
                            request_id,
                            enabled: true,
                            available: manager.is_some(),
                            sessions,
                        });
                    } else {
                        watchers.remove(&connection);
                        if watchers.is_empty() {
                            manager = None;
                            last_sessions.clear();
                        }
                        push_outcome(MediaControlsOutcome::WatchSet {
                            connection,
                            request_id,
                            enabled: false,
                            available: true,
                            sessions: Vec::new(),
                        });
                    }
                }
                WorkerCommand::Invoke {
                    connection,
                    request_id,
                    window_id,
                    source_aumid,
                    action,
                } => {
                    let result = if !allowed {
                        Err(anyhow::anyhow!("session authority unavailable"))
                    } else if let Some(state) = &manager {
                        invoke_session_action(&state.manager, &source_aumid, action)
                    } else {
                        Err(anyhow::anyhow!("SMTC manager is not active"))
                    };
                    push_outcome(MediaControlsOutcome::Invoked {
                        connection,
                        request_id,
                        window_id,
                        action,
                        error: result.err().map(|e| format!("{e:#}")),
                    });
                }
            }
        }
        if shutdown {
            break;
        }
        if allowed && !watchers.is_empty() {
            if manager.is_none()
                && let Ok(state) = init_manager(&wake)
            {
                manager = Some(state);
            }
            if let Some(state) = &mut manager {
                let sessions = read_sessions(&state.manager, &wake, &mut state.bound_sessions);
                if sessions != last_sessions {
                    last_sessions = sessions.clone();
                    push_outcome(MediaControlsOutcome::SessionsChanged {
                        connections: watchers.iter().copied().collect(),
                        sessions,
                    });
                }
            }
        }
        // Pure event-driven wait: woken immediately by commands, SMTC
        // SessionsChanged, or per-session PlaybackInfoChanged callbacks.
        // SAFETY: wake is a live owned auto-reset event handle.
        let wait = unsafe { WaitForSingleObject(HANDLE(wake.as_raw_handle()), INFINITE) };
        if wait != WAIT_OBJECT_0 {
            break;
        }
    }

    drop(manager);
    if com_ok {
        // SAFETY: balances CoInitializeEx on this dedicated worker thread.
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_classic_win32_browser_and_uwp_smtc_sessions_to_windows() {
        let chrome_group = taskbar_group_id(Some("Chrome"), None, None);
        let spotify_aumid = "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify";
        let spotify_group = taskbar_group_id(Some(spotify_aumid), None, None);
        let sessions = vec![
            RawMediaSession {
                source_aumid: "QQMusic.exe".into(),
                playing: true,
                can_previous: true,
                can_play_pause: true,
                can_next: true,
                title: Some("Song A".into()),
                artist: Some("Singer A".into()),
            },
            RawMediaSession {
                source_aumid: "Chrome".into(),
                playing: false,
                can_previous: false,
                can_play_pause: true,
                can_next: true,
                title: None,
                artist: None,
            },
            RawMediaSession {
                source_aumid: spotify_aumid.into(),
                playing: true,
                can_previous: true,
                can_play_pause: true,
                can_next: false,
                title: Some("Song C".into()),
                artist: None,
            },
        ];
        let candidates = vec![
            WindowMatchCandidate {
                window_id: 10,
                app_group_id: taskbar_group_id(
                    None,
                    None,
                    Some(Path::new(
                        r"C:\Program Files (x86)\Tencent\QQMusic\QQMusic.exe",
                    )),
                ),
                app_name: Some("QQ音乐".into()),
                exe_filename: Some("QQMusic.exe".into()),
            },
            WindowMatchCandidate {
                window_id: 20,
                app_group_id: chrome_group,
                app_name: Some("Google Chrome".into()),
                exe_filename: Some("chrome.exe".into()),
            },
            WindowMatchCandidate {
                window_id: 30,
                app_group_id: spotify_group,
                app_name: Some("Spotify".into()),
                exe_filename: Some("Spotify.exe".into()),
            },
            WindowMatchCandidate {
                window_id: 40,
                app_group_id: None,
                app_name: Some("Notepad".into()),
                exe_filename: Some("notepad.exe".into()),
            },
        ];

        let (controls, aumids) = resolve_window_controls(&sessions, &candidates);
        assert_eq!(controls.len(), 3);
        assert_eq!(
            controls[0],
            WindowMediaControls {
                window_id: 10,
                playing: true,
                can_previous: true,
                can_play_pause: true,
                can_next: true,
                title: Some("Song A".into()),
                artist: Some("Singer A".into()),
            }
        );
        assert_eq!(
            controls[1],
            WindowMediaControls {
                window_id: 20,
                playing: false,
                can_previous: false,
                can_play_pause: true,
                can_next: true,
                title: None,
                artist: None,
            }
        );
        assert_eq!(
            controls[2],
            WindowMediaControls {
                window_id: 30,
                playing: true,
                can_previous: true,
                can_play_pause: true,
                can_next: false,
                title: Some("Song C".into()),
                artist: None,
            }
        );
        assert_eq!(aumids.get(&10).map(String::as_str), Some("QQMusic.exe"));
        assert_eq!(aumids.get(&20).map(String::as_str), Some("Chrome"));
        assert_eq!(aumids.get(&30).map(String::as_str), Some(spotify_aumid));
        assert!(!aumids.contains_key(&40));
    }

    #[test]
    fn skips_sessions_with_no_enabled_controls_and_matches_known_folder_aumids() {
        let sessions = vec![
            RawMediaSession {
                source_aumid: "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\\VideoLAN\\VLC\\vlc.exe"
                    .into(),
                playing: true,
                can_previous: false,
                can_play_pause: true,
                can_next: false,
                title: None,
                artist: None,
            },
            RawMediaSession {
                source_aumid: "Muted.exe".into(),
                playing: false,
                can_previous: false,
                can_play_pause: false,
                can_next: false,
                title: None,
                artist: None,
            },
        ];
        let candidates = vec![
            WindowMatchCandidate {
                window_id: 55,
                app_group_id: None,
                app_name: Some("VLC".into()),
                exe_filename: Some("VLC.EXE".into()),
            },
            WindowMatchCandidate {
                window_id: 56,
                app_group_id: None,
                app_name: Some("Muted".into()),
                exe_filename: Some("Muted.exe".into()),
            },
        ];

        let (controls, aumids) = resolve_window_controls(&sessions, &candidates);
        assert_eq!(controls.len(), 1);
        assert_eq!(controls[0].window_id, 55);
        assert!(aumids.contains_key(&55));
        assert!(!aumids.contains_key(&56));
    }
}
