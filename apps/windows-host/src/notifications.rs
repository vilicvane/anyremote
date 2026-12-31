//! Non-invasive Windows 11 system Toast notification listener and bidirectional
//! dismiss/activation worker for authorized remote sessions.
//!
//! Design invariants:
//! - Runs on a dedicated MTA worker thread integrated with `Runtime`'s wait loop
//!   via Win32 event handles (`INFINITE` wait when idle/unwatched).
//! - Snapshots existing Action Center notifications as a baseline whenever
//!   observation activates so historical notifications never flood the client.
//! - Ignores AnyRemote's own AUMID (`AnyRemote.*`) to prevent feedback loops.

#[path = "notifications_activator.rs"]
mod activator;

use crate::app_identity::{sanitize_app_name, taskbar_group_id};
use anyhow::{Context, Result};
use anyremote_session::{RequestId, SystemNotification};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use windows::{
    Foundation::{Size, TypedEventHandler},
    Storage::Streams::DataReader,
    UI::Notifications::{
        KnownNotificationBindings,
        Management::{UserNotificationListener, UserNotificationListenerAccessStatus},
        NotificationKinds, UserNotification, UserNotificationChangedEventArgs,
    },
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
        },
        UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
};

const MAX_PNG_BYTES: usize = 65_536;
const MAX_TITLE_BYTES: usize = 256;
const MAX_BODY_LINES: usize = 4;
const MAX_BODY_LINE_BYTES: usize = 512;
const MAX_ICON_CACHE: usize = 128;
/// Bounded cache of recently removed notification metadata so clicking a
/// mirrored toast that just auto-dismissed on the host still retains its AUMID
/// and launch payload.
const MAX_RECENT_META: usize = 64;
/// Safety reconciliation interval while actively watching in case WinRT omits
/// a `NotificationChanged` callback for an unpackaged Win32 process.
const ACTIVE_RECONCILE_MS: u32 = 10_000;
/// Difference between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01) in ms.
const WINDOWS_TO_UNIX_EPOCH_MS: i64 = 11_644_473_600_000;

#[derive(Clone, Debug)]
pub(crate) struct ActivatedNotificationMeta {
    pub aumid: Option<String>,
    pub app_name: Option<String>,
    pub app_group_id: Option<String>,
    launch: Option<activator::ToastLaunchInfo>,
}

pub(crate) enum NotificationOutcome {
    WatchSet {
        connection: u64,
        request_id: RequestId,
        enabled: bool,
        available: bool,
    },
    Posted {
        connections: Vec<u64>,
        notification: SystemNotification,
    },
    Removed {
        connections: Vec<u64>,
        notification_id: u32,
    },
    Activated {
        connection: u64,
        request_id: RequestId,
        notification_id: u32,
        meta: Option<ActivatedNotificationMeta>,
        activated_by_callback: bool,
        activated_target_aumid: Option<&'static str>,
        error: Option<String>,
    },
    Dismissed {
        connection: u64,
        request_id: RequestId,
        notification_id: u32,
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
    Activate {
        connection: u64,
        request_id: RequestId,
        notification_id: u32,
    },
    Dismiss {
        connection: u64,
        request_id: RequestId,
        notification_id: u32,
    },
    Disconnect(u64),
    Shutdown,
}

struct Shared {
    commands: VecDeque<WorkerCommand>,
    outcomes: VecDeque<NotificationOutcome>,
}

struct SendableEvent(isize);
// SAFETY: Win32 event handles are kernel objects valid across threads while owned by NotificationHost.
unsafe impl Send for SendableEvent {}
impl SendableEvent {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
    fn signal(&self) {
        // SAFETY: event handle stays valid until the worker thread exits before NotificationHost drops.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

pub(crate) fn is_non_activatable_system_toast_aumid(aumid: &str) -> bool {
    activator::is_non_activatable_system_toast_aumid(aumid)
}

pub(crate) fn run_activate_worker() -> Result<()> {
    activator::run_activate_worker()
}

pub(crate) fn activate_aumid_in_medium(aumid: &str) {
    activator::activate_aumid_in_medium(aumid);
}

pub(crate) struct NotificationHost {
    shared: Arc<Mutex<Shared>>,
    wake_event: Arc<OwnedHandle>,
    reply_event: OwnedHandle,
    allowed: std::cell::Cell<bool>,
    worker: Option<JoinHandle<()>>,
}

impl NotificationHost {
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
            .name("anyremote-notifications".into())
            .spawn(move || {
                run_worker(worker_shared, worker_wake, worker_reply, initial_allowed);
            })
            .context("spawn notification listener worker thread")?;
        Ok(Self {
            shared,
            wake_event,
            reply_event,
            allowed: std::cell::Cell::new(initial_allowed),
            worker: Some(worker),
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled() -> Result<Self> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared {
                commands: VecDeque::new(),
                outcomes: VecDeque::new(),
            })),
            wake_event: Arc::new(create_auto_reset_event()?),
            reply_event: create_auto_reset_event()?,
            allowed: std::cell::Cell::new(false),
            worker: None,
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

    pub(crate) fn set_watch(&self, connection: u64, request_id: RequestId, enabled: bool) {
        self.enqueue(WorkerCommand::SetWatch {
            connection,
            request_id,
            enabled,
        });
    }

    pub(crate) fn activate(&self, connection: u64, request_id: RequestId, notification_id: u32) {
        self.enqueue(WorkerCommand::Activate {
            connection,
            request_id,
            notification_id,
        });
    }

    pub(crate) fn dismiss(&self, connection: u64, request_id: RequestId, notification_id: u32) {
        self.enqueue(WorkerCommand::Dismiss {
            connection,
            request_id,
            notification_id,
        });
    }

    pub(crate) fn disconnect(&self, connection: u64) {
        self.enqueue(WorkerCommand::Disconnect(connection));
    }

    pub(crate) fn drain(&self) -> Vec<NotificationOutcome> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcomes.drain(..).collect()
    }

    fn enqueue(&self, command: WorkerCommand) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.push_back(command);
        }
        // SAFETY: wake_event is owned by NotificationHost.
        unsafe {
            let _ = SetEvent(HANDLE(self.wake_event.as_raw_handle()));
        }
    }
}

impl Drop for NotificationHost {
    fn drop(&mut self) {
        self.enqueue(WorkerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn create_auto_reset_event() -> Result<OwnedHandle> {
    // SAFETY: unnamed auto-reset kernel event closed via OwnedHandle.
    let raw = unsafe { CreateEventW(None, false, false, None) }
        .context("create notification synchronization event")?;
    // SAFETY: raw is a newly created valid Win32 event handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

struct MtaGuard;
impl Drop for MtaGuard {
    fn drop(&mut self) {
        // SAFETY: balances one successful CoInitializeEx on this worker thread.
        unsafe {
            CoUninitialize();
        }
    }
}

struct ListenerSession {
    listener: UserNotificationListener,
    event_token: Option<i64>,
}

impl Drop for ListenerSession {
    fn drop(&mut self) {
        if let Some(token) = self.event_token.take() {
            let _ = self.listener.RemoveNotificationChanged(token);
        }
    }
}

struct WorkerState {
    allowed: bool,
    watchers: BTreeSet<u64>,
    active_baseline_ready: bool,
    baseline_ids: HashSet<u32>,
    live: HashMap<u32, ActivatedNotificationMeta>,
    recent_meta: VecDeque<(u32, ActivatedNotificationMeta)>,
    icon_cache: HashMap<String, Option<Vec<u8>>>,
    activator_resolver: activator::ToastActivatorResolver,
    session: Option<ListenerSession>,
    access_checked: bool,
}

impl WorkerState {
    fn ensure_listener(&mut self, wake_raw: isize) -> bool {
        if self.session.is_some() {
            return true;
        }
        if self.access_checked {
            return false;
        }
        self.access_checked = true;

        let Ok(listener) = UserNotificationListener::Current() else {
            return false;
        };
        let Ok(op) = listener.RequestAccessAsync() else {
            return false;
        };
        let Ok(status) = op.join() else {
            return false;
        };
        if status != UserNotificationListenerAccessStatus::Allowed {
            crate::diagnostic!(
                "Windows UserNotificationListener access status: {status:?} (system notification mirroring disabled)"
            );
            return false;
        }

        let handler =
            TypedEventHandler::<UserNotificationListener, UserNotificationChangedEventArgs>::new(
                move |_sender, _args| {
                    // SAFETY: wake_raw remains valid until ListenerSession drops before worker exits.
                    unsafe {
                        let _ = SetEvent(HANDLE(wake_raw as *mut _));
                    }
                    Ok(())
                },
            );
        let event_token = listener.NotificationChanged(&handler).ok();
        self.session = Some(ListenerSession {
            listener,
            event_token,
        });
        true
    }

    fn is_active(&self) -> bool {
        self.allowed && !self.watchers.is_empty() && self.session.is_some()
    }

    fn reset_active_tracking(&mut self) {
        self.active_baseline_ready = false;
        self.baseline_ids.clear();
        self.live.clear();
        self.recent_meta.clear();
    }

    fn remember_recent_meta(&mut self, id: u32, meta: ActivatedNotificationMeta) {
        self.recent_meta.retain(|(existing, _)| *existing != id);
        if self.recent_meta.len() >= MAX_RECENT_META {
            self.recent_meta.pop_front();
        }
        self.recent_meta.push_back((id, meta));
    }

    fn take_recent_meta(&mut self, id: u32) -> Option<ActivatedNotificationMeta> {
        let pos = self
            .recent_meta
            .iter()
            .position(|(existing, _)| *existing == id)?;
        self.recent_meta.remove(pos).map(|(_, meta)| meta)
    }

    fn reconcile(&mut self, outcomes: &mut Vec<NotificationOutcome>) {
        if !self.is_active() {
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let Ok(op) = session
            .listener
            .GetNotificationsAsync(NotificationKinds::Toast)
        else {
            return;
        };
        let Ok(list) = op.join() else {
            return;
        };

        let mut current_ids = HashSet::new();
        let mut newly_found = Vec::new();
        for notification in list {
            let Ok(id) = notification.Id() else {
                continue;
            };
            current_ids.insert(id);
            if !self.active_baseline_ready {
                self.baseline_ids.insert(id);
                continue;
            }
            if !self.baseline_ids.contains(&id) && !self.live.contains_key(&id) {
                newly_found.push((id, notification));
            }
        }

        if !self.active_baseline_ready {
            self.active_baseline_ready = true;
            return;
        }

        // Prune baseline IDs that disappeared from Action Center.
        self.baseline_ids.retain(|id| current_ids.contains(id));

        let connections: Vec<u64> = self.watchers.iter().copied().collect();

        // Report newly arrived notifications.
        for (id, raw) in newly_found {
            let Some((wire, meta)) = extract_notification(id, &raw, &mut self.icon_cache) else {
                self.baseline_ids.insert(id);
                continue;
            };
            self.live.insert(id, meta);
            outcomes.push(NotificationOutcome::Posted {
                connections: connections.clone(),
                notification: wire,
            });
        }

        // Report previously forwarded notifications that vanished on the host.
        let removed: Vec<u32> = self
            .live
            .keys()
            .copied()
            .filter(|id| !current_ids.contains(id))
            .collect();
        for id in removed {
            if let Some(meta) = self.live.remove(&id) {
                self.remember_recent_meta(id, meta);
            }
            outcomes.push(NotificationOutcome::Removed {
                connections: connections.clone(),
                notification_id: id,
            });
        }
    }

    fn remove_on_host(
        &mut self,
        notification_id: u32,
    ) -> Result<Option<ActivatedNotificationMeta>, String> {
        let meta = self.live.remove(&notification_id);
        self.baseline_ids.remove(&notification_id);
        if let Some(session) = &self.session
            && let Err(err) = session.listener.RemoveNotification(notification_id)
        {
            // Removing an already-cleared notification can fail benignly if it
            // vanished concurrently; keep metadata so activation still proceeds.
            if meta.is_none() {
                return Err(format!(
                    "remove Windows notification {notification_id}: {err}"
                ));
            }
        }
        Ok(meta)
    }
}

fn run_worker(
    shared: Arc<Mutex<Shared>>,
    wake_event: Arc<OwnedHandle>,
    reply_event: SendableEvent,
    initial_allowed: bool,
) {
    // SAFETY: initialize MTA on dedicated WinRT notification listener worker thread.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let _com = com_ok.then_some(MtaGuard);

    let wake_raw = wake_event.as_raw_handle() as isize;
    let mut state = WorkerState {
        allowed: initial_allowed,
        watchers: BTreeSet::new(),
        active_baseline_ready: false,
        baseline_ids: HashSet::new(),
        live: HashMap::new(),
        recent_meta: VecDeque::new(),
        icon_cache: HashMap::new(),
        activator_resolver: activator::ToastActivatorResolver::default(),
        session: None,
        access_checked: false,
    };

    loop {
        let commands: Vec<WorkerCommand> = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.commands.drain(..).collect()
        };

        let mut shutdown = false;
        let mut outcomes = Vec::new();
        for command in commands {
            match command {
                WorkerCommand::SetAllowed(allowed) => {
                    if state.allowed != allowed {
                        state.allowed = allowed;
                        if !allowed {
                            state.reset_active_tracking();
                        }
                    }
                }
                WorkerCommand::SetWatch {
                    connection,
                    request_id,
                    enabled,
                } => {
                    let available = if enabled {
                        let ok = com_ok && state.ensure_listener(wake_raw);
                        if ok {
                            state.watchers.insert(connection);
                        }
                        ok
                    } else {
                        state.watchers.remove(&connection);
                        if state.watchers.is_empty() {
                            state.reset_active_tracking();
                        }
                        state.session.is_some()
                    };
                    outcomes.push(NotificationOutcome::WatchSet {
                        connection,
                        request_id,
                        enabled: enabled && available,
                        available,
                    });
                }
                WorkerCommand::Activate {
                    connection,
                    request_id,
                    notification_id,
                } => {
                    // Try invoking the source app's registered Toast
                    // `CustomActivator` (or protocol URI) BEFORE removing the
                    // notification from Action Center so browsers/Electron/
                    // modern Win32 apps receive their original launch args and
                    // navigate straight to the exact tab or item.
                    let mut meta_preview = state
                        .live
                        .get(&notification_id)
                        .cloned()
                        .or_else(|| state.take_recent_meta(notification_id));
                    if let Some(meta) = meta_preview.as_mut()
                        && (meta.aumid.is_none() || meta.launch.is_none())
                        && let Some(record) = activator::read_wpn_toast_record(notification_id)
                    {
                        if meta.aumid.is_none()
                            && let Some(primary_id) = record.primary_id
                        {
                            if meta.app_group_id.is_none() {
                                meta.app_group_id = group_id_for_aumid(&primary_id);
                            }
                            meta.aumid = Some(primary_id);
                        }
                        if meta.launch.is_none() {
                            meta.launch = record.launch;
                        }
                    } else if meta_preview.is_none()
                        && let Some(record) = activator::read_wpn_toast_record(notification_id)
                    {
                        let app_group_id =
                            record.primary_id.as_deref().and_then(group_id_for_aumid);
                        meta_preview = Some(ActivatedNotificationMeta {
                            aumid: record.primary_id,
                            app_name: None,
                            app_group_id,
                            launch: record.launch,
                        });
                    }
                    let activation = meta_preview
                        .as_ref()
                        .and_then(|meta| {
                            meta.aumid.as_deref().map(|aumid| {
                                activator::invoke_toast_activation(
                                    aumid,
                                    meta.launch.as_ref(),
                                    &mut state.activator_resolver,
                                )
                            })
                        })
                        .unwrap_or_default();
                    let activated_by_callback = activation.invoked;
                    let activated_target_aumid = activation.target_aumid;
                    match state.remove_on_host(notification_id) {
                        Ok(removed_meta) => outcomes.push(NotificationOutcome::Activated {
                            connection,
                            request_id,
                            notification_id,
                            meta: meta_preview.or(removed_meta),
                            activated_by_callback,
                            activated_target_aumid,
                            error: None,
                        }),
                        Err(error) => outcomes.push(NotificationOutcome::Activated {
                            connection,
                            request_id,
                            notification_id,
                            meta: meta_preview,
                            activated_by_callback,
                            activated_target_aumid,
                            error: (!activated_by_callback).then_some(error),
                        }),
                    }
                }
                WorkerCommand::Dismiss {
                    connection,
                    request_id,
                    notification_id,
                } => match state.remove_on_host(notification_id) {
                    Ok(_) => outcomes.push(NotificationOutcome::Dismissed {
                        connection,
                        request_id,
                        notification_id,
                        error: None,
                    }),
                    Err(error) => outcomes.push(NotificationOutcome::Dismissed {
                        connection,
                        request_id,
                        notification_id,
                        error: Some(error),
                    }),
                },
                WorkerCommand::Disconnect(connection) => {
                    state.watchers.remove(&connection);
                    if state.watchers.is_empty() {
                        state.reset_active_tracking();
                    }
                }
                WorkerCommand::Shutdown => {
                    shutdown = true;
                }
            }
        }

        if shutdown {
            break;
        }

        state.reconcile(&mut outcomes);

        if !outcomes.is_empty() {
            {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.outcomes.extend(outcomes);
            }
            reply_event.signal();
        }

        let timeout = if state.is_active() {
            ACTIVE_RECONCILE_MS
        } else {
            INFINITE
        };
        // SAFETY: wake_event is valid for the full lifetime of this worker loop.
        let wait = unsafe { WaitForSingleObject(HANDLE(wake_event.as_raw_handle()), timeout) };
        if wait != WAIT_OBJECT_0 && !state.is_active() {
            break;
        }
    }

    // Explicitly unregister WinRT event handler before releasing COM/MTA.
    state.session = None;
}

fn group_id_for_aumid(aumid: &str) -> Option<String> {
    resolve_known_folder_aumid_path(aumid)
        .and_then(|path| taskbar_group_id(None, None, Some(&path)))
        .or_else(|| taskbar_group_id(Some(aumid), None, None))
}

fn extract_notification(
    id: u32,
    raw: &UserNotification,
    icon_cache: &mut HashMap<String, Option<Vec<u8>>>,
) -> Option<(SystemNotification, ActivatedNotificationMeta)> {
    let wpn_record = activator::read_wpn_toast_record(id);
    let app_info = raw.AppInfo().ok();
    let aumid = app_info
        .as_ref()
        .and_then(|info| info.AppUserModelId().ok())
        .map(|s| s.to_string())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| wpn_record.as_ref().and_then(|r| r.primary_id.clone()));

    // Never mirror AnyRemote's own notifications.
    if let Some(aumid_str) = aumid.as_deref()
        && is_self_aumid(aumid_str)
    {
        return None;
    }

    let app_name = app_info
        .as_ref()
        .and_then(|info| info.DisplayInfo().ok())
        .and_then(|disp| disp.DisplayName().ok())
        .and_then(|s| sanitize_app_name(&s.to_string()));

    let app_group_id = aumid.as_deref().and_then(group_id_for_aumid);

    let (title, body) = extract_toast_texts(raw)?;

    let created_at_unix_ms = raw
        .CreationTime()
        .ok()
        .map(|dt| windows_ticks_to_unix_ms(dt.UniversalTime))
        .unwrap_or(0);

    let icon_png = aumid.as_ref().and_then(|key| {
        if let Some(cached) = icon_cache.get(key) {
            return cached.clone();
        }
        let fetched = app_info.as_ref().and_then(extract_app_logo_png);
        if icon_cache.len() >= MAX_ICON_CACHE {
            icon_cache.clear();
        }
        icon_cache.insert(key.clone(), fetched.clone());
        fetched
    });

    let launch = wpn_record.and_then(|r| r.launch);
    let wire = SystemNotification {
        notification_id: id,
        app_name: app_name.clone(),
        app_group_id: app_group_id.clone(),
        title,
        body,
        icon_png,
        created_at_unix_ms,
    };
    let meta = ActivatedNotificationMeta {
        aumid,
        app_name,
        app_group_id,
        launch,
    };
    Some((wire, meta))
}

fn extract_toast_texts(raw: &UserNotification) -> Option<(String, Vec<String>)> {
    let binding_name = KnownNotificationBindings::ToastGeneric().ok()?;
    let binding = raw
        .Notification()
        .ok()?
        .Visual()
        .ok()?
        .GetBinding(&binding_name)
        .ok()?;
    let elements = binding.GetTextElements().ok()?;

    let mut lines = Vec::new();
    for el in elements {
        if let Ok(text) = el.Text() {
            let clean = sanitize_notification_text(&text.to_string(), MAX_BODY_LINE_BYTES);
            if !clean.is_empty() {
                lines.push(clean);
            }
        }
    }

    split_title_and_body(lines)
}

fn extract_app_logo_png(app_info: &windows::ApplicationModel::AppInfo) -> Option<Vec<u8>> {
    let display = app_info.DisplayInfo().ok()?;
    let stream_ref = display
        .GetLogo(Size {
            Width: 64.0,
            Height: 64.0,
        })
        .ok()?;
    let stream = stream_ref.OpenReadAsync().ok()?.join().ok()?;
    let size = usize::try_from(stream.Size().ok()?).ok()?;
    if size == 0 || size > MAX_PNG_BYTES {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let loaded = reader.LoadAsync(size as u32).ok()?.join().ok()? as usize;
    if loaded == 0 || loaded > MAX_PNG_BYTES {
        return None;
    }
    let mut bytes = vec![0u8; loaded];
    reader.ReadBytes(&mut bytes).ok()?;
    bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(bytes)
}

fn is_self_aumid(aumid: &str) -> bool {
    aumid.to_ascii_lowercase().starts_with("anyremote.")
}

/// Resolves a Win32 KnownFolder-GUID Toast AUMID (such as
/// `{6D809377-6AF0-444B-8957-A3773F02200E}\Tencent\Weixin\Weixin.exe`) to its
/// canonical filesystem path so `taskbar_group_id` matches the live window
/// catalog's executable path hash on both host and client.
fn resolve_known_folder_aumid_path(aumid: &str) -> Option<PathBuf> {
    let trimmed = aumid.trim();
    let rest = trimmed.strip_prefix('{')?;
    let (guid_part, rel) = rest.split_once("}\\")?;
    let rel = rel.trim_start_matches(['\\', '/']);
    if rel.is_empty() || rel.contains("..") {
        return None;
    }
    let folder_id = activator::parse_guid_string(guid_part)?;
    // SAFETY: queries a read-only KnownFolder path allocated by COM and freed below.
    let raw = unsafe { SHGetKnownFolderPath(&folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: `raw` is a NUL-terminated UTF-16 string valid until `CoTaskMemFree`.
    let base = unsafe { raw.to_string() }.ok();
    // SAFETY: balances the COM allocation returned by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }
    let base = base?;
    if base.is_empty() {
        return None;
    }
    Some(PathBuf::from(base).join(rel))
}

fn windows_ticks_to_unix_ms(universal_time: i64) -> i64 {
    (universal_time / 10_000).saturating_sub(WINDOWS_TO_UNIX_EPOCH_MS)
}

fn sanitize_notification_text(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c != '\0' && (!c.is_control() || matches!(c, '\n' | '\r' | '\t')))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !trimmed.is_char_boundary(boundary) {
        boundary -= 1;
    }
    trimmed[..boundary].trim().to_owned()
}

fn split_title_and_body(lines: Vec<String>) -> Option<(String, Vec<String>)> {
    let mut iter = lines.into_iter().filter(|s| !s.is_empty());
    let title = sanitize_notification_text(&iter.next()?, MAX_TITLE_BYTES);
    if title.is_empty() {
        return None;
    }
    let body: Vec<String> = iter.take(MAX_BODY_LINES).collect();
    Some((title, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_text_and_epoch_helpers_bound_and_filter_properly() {
        assert!(is_self_aumid("AnyRemote.Desktop"));
        assert!(is_self_aumid("anyremote.toastprobe"));
        assert!(!is_self_aumid("OpenAI.Codex_2p2nqsd0c76g0!App"));

        assert_eq!(
            windows_ticks_to_unix_ms(WINDOWS_TO_UNIX_EPOCH_MS * 10_000),
            0
        );
        assert_eq!(
            windows_ticks_to_unix_ms((WINDOWS_TO_UNIX_EPOCH_MS + 1_700_000_000_000) * 10_000),
            1_700_000_000_000
        );

        assert_eq!(split_title_and_body(vec![]), None);
        let (title, body) = split_title_and_body(vec![
            "  微信消息\0  ".into(),
            "第一行".into(),
            "第二行".into(),
            "第三行".into(),
            "第四行".into(),
            "第五行应被截断".into(),
        ])
        .unwrap();
        assert_eq!(title, "微信消息");
        assert_eq!(body, vec!["第一行", "第二行", "第三行", "第四行"]);
    }

    #[test]
    fn resolves_known_folder_aumid_to_matching_executable_group_id() {
        let aumid = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";
        let resolved = resolve_known_folder_aumid_path(aumid).expect("System32 known folder");
        assert!(
            resolved
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(r"\system32\windowspowershell\v1.0\powershell.exe"),
            "unexpected resolved path: {resolved:?}"
        );
        let from_aumid = taskbar_group_id(None, None, Some(&resolved));
        let from_exe = taskbar_group_id(None, None, Some(resolved.as_path()));
        assert_eq!(from_aumid, from_exe);
        assert!(from_aumid.is_some());
        assert_eq!(
            resolve_known_folder_aumid_path(
                "Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows"
            ),
            None
        );
        assert_eq!(
            resolve_known_folder_aumid_path(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\..\cmd.exe"),
            None
        );
    }

    #[test]
    fn worker_state_recent_meta_preserves_bounded_recently_removed_notifications() {
        let mut state = WorkerState {
            allowed: true,
            watchers: BTreeSet::new(),
            active_baseline_ready: true,
            baseline_ids: HashSet::new(),
            live: HashMap::new(),
            recent_meta: VecDeque::new(),
            icon_cache: HashMap::new(),
            activator_resolver: activator::ToastActivatorResolver::default(),
            session: None,
            access_checked: false,
        };
        for id in 1..=(MAX_RECENT_META as u32 + 5) {
            state.remember_recent_meta(
                id,
                ActivatedNotificationMeta {
                    aumid: Some(format!("dev.example.app-{id}")),
                    app_name: None,
                    app_group_id: None,
                    launch: None,
                },
            );
        }
        assert_eq!(state.recent_meta.len(), MAX_RECENT_META);
        assert!(state.take_recent_meta(1).is_none());
        let latest = state
            .take_recent_meta(MAX_RECENT_META as u32 + 5)
            .expect("latest removed notification metadata retained");
        assert_eq!(latest.aumid.as_deref(), Some("dev.example.app-69"));
        assert!(state.take_recent_meta(MAX_RECENT_META as u32 + 5).is_none());
    }
}
