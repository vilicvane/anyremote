use crate::{
    model::Directory,
    remote::{Attempt, ReconnectWindowSnapshot, RemoteConfig, RemoteSession},
};
use anyremote_debug_client::EmbeddedClient;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// Bounded exponential backoff when a desired-online remote host restarts or
/// drops connectivity, avoiding tight QUIC handshake loops while recovering promptly.
const RECONNECT_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
/// Grace window after the exclusive-mode standby gate acknowledges mTLS and
/// closes with `"waking exclusive session"` while loopback RDP and the host
/// process start on UDP 24946. Keeps UI status steadily `"connecting"`.
const EXCLUSIVE_WAKEUP_GRACE: Duration = Duration::from_secs(20);
/// Steady poll interval while waiting for an exclusive host session to bind.
const EXCLUSIVE_WAKEUP_POLL_DELAY: Duration = Duration::from_millis(600);

pub(super) struct ObserveOutcome {
    pub changed: bool,
    pub reconnect: Option<(u64, Duration)>,
    pub restore_windows: Option<(RemoteSession, Vec<ReconnectWindowSnapshot>)>,
}

pub(super) struct Entry {
    pub config: RemoteConfig,
    pub directory: Directory,
    pub session: Option<RemoteSession>,
    pub desired_online: bool,
    pub suppress_reconnect_on_offline: bool,
    pub waking_until: Option<Instant>,
    pub reconnect_failures: u32,
    pub reconnect_generation: u64,
    pub reconnect_task: Option<tauri::async_runtime::JoinHandle<()>>,
    pub pending_reconnect_restore: Vec<ReconnectWindowSnapshot>,
}

impl Entry {
    pub fn connected_or_starting(&self) -> bool {
        self.session.is_some() && self.directory.backends[0].status != "offline"
    }

    fn active_or_waking(&self, now: Instant) -> bool {
        self.connected_or_starting() || self.waking_until.is_some_and(|until| now < until)
    }

    fn cancel_reconnect_timer(&mut self) {
        self.reconnect_generation = self.reconnect_generation.wrapping_add(1);
        if let Some(task) = self.reconnect_task.take() {
            task.abort();
        }
    }
}

fn is_exclusive_wakeup_reason(description: &str) -> bool {
    description.contains("waking exclusive session")
}

fn is_protocol_mismatch_reason(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("protocol version mismatch")
        || lower.contains("unsupported session alpn protocol")
        || lower.contains("invalid session welcome or protocol version")
        || lower.contains("unsupported channel/version")
        || lower.contains("no application protocol")
        || lower.contains("peer doesn't support any known protocol")
        || lower.contains("error 120")
}

/// Returns `Some(friendly_message)` when the disconnect reason represents a
/// terminal host/local decision that must halt background auto-reconnect
/// (empty string keeps the raw description).
fn permanent_disconnect_message(description: &str) -> Option<&'static str> {
    if is_protocol_mismatch_reason(description) {
        Some("与宿主机协议版本不兼容，请将客户端与宿主机升级到一致版本后重试。")
    } else if description.contains("local session active") {
        Some("远端电脑正在本地使用此会话。")
    } else if description.contains("control returned to host") {
        Some("已将会话控制权交还给远端电脑。")
    } else if description.contains("disconnected by local operator") {
        Some("远端电脑已主动断开连接。")
    } else if description.contains("client authorization revoked")
        || description.contains("(code 3)")
        || description.contains("请检查客户端身份文件和图形设备后重试")
    {
        Some("")
    } else {
        None
    }
}

fn is_local_return_status(status: &str, description: &str) -> bool {
    status == "restricted"
        && matches!(
            description,
            "正在将控制权交还给远端电脑。" | "远端电脑正在本地使用此会话。"
        )
}

#[derive(Default)]
pub(super) struct Remotes {
    entries: Vec<Entry>,
    next_attempt: u64,
    // A replacement may have a different profile ID and the same listening address.
    lifecycle: BTreeMap<SocketAddr, Worker>,
    closed: bool,
}

#[derive(Default)]
struct Transition {
    retired: Option<EmbeddedClient>,
    next: Option<RemoteSession>,
}

struct Worker {
    pending: Arc<Mutex<Option<Transition>>>,
    stopped: oneshot::Receiver<()>,
}

impl Worker {
    fn start(work: Transition) -> Self {
        let pending = Arc::new(Mutex::new(Some(work)));
        let queue = pending.clone();
        let (done, stopped) = oneshot::channel();
        tauri::async_runtime::spawn_blocking(move || {
            loop {
                let work = {
                    let mut slot = queue.lock().unwrap();
                    let Some(work) = slot.take() else { break };
                    if work.retired.is_none() && work.next.is_none() {
                        break;
                    }
                    *slot = Some(Transition::default());
                    work
                };
                drop(work.retired);
                if let Some(next) = work.next {
                    next.start();
                }
            }
            let _ = done.send(());
        });
        Self { pending, stopped }
    }

    /// Only one viewer can have started at this address. Preserve its join and
    /// replace queued starts with the most recent intent while a driver is busy.
    fn replace(&self, work: &mut Transition) -> bool {
        let mut slot = self.pending.lock().unwrap();
        let Some(queued) = &mut *slot else {
            return false;
        };
        if let Some(retired) = work.retired.take() {
            debug_assert!(queued.retired.is_none());
            queued.retired = Some(retired);
        }
        queued.next = work.next.take();
        true
    }
}

impl Remotes {
    pub fn check(&self, config: &RemoteConfig) -> Result<(), String> {
        if self.closed {
            return Err("客户端已退出。".into());
        }
        if let Ok(entry) = self.entry(&config.backend_id)
            && !entry.config.same_endpoint(config)
            && entry.active_or_waking(Instant::now())
        {
            return Err("请先断开连接，再更换地址或身份文件。".into());
        }
        Ok(())
    }

    pub fn entry(&self, id: &str) -> Result<&Entry, String> {
        self.entries
            .iter()
            .find(|e| e.config.backend_id == id)
            .ok_or_else(|| "连接配置已移除。".into())
    }

    pub fn entry_mut(&mut self, id: &str) -> Result<&mut Entry, String> {
        self.entries
            .iter_mut()
            .find(|e| e.config.backend_id == id)
            .ok_or_else(|| "连接配置已移除。".into())
    }

    pub fn check_start(&self, id: &str) -> Result<Option<RemoteConfig>, String> {
        let entry = self.entry(id)?;
        if entry.connected_or_starting() {
            return Ok(None);
        }
        let now = Instant::now();
        if self.entries.iter().any(|other| {
            other.config.backend_id != id
                && other.config.address == entry.config.address
                && other.active_or_waking(now)
        }) {
            return Err("该地址已有连接，请先断开后再连接。".into());
        }
        Ok(Some(entry.config.clone()))
    }

    /// Returns false when an environment override names an existing saved endpoint.
    pub fn install(&mut self, config: RemoteConfig) -> Result<bool, String> {
        if config.temporary
            && self
                .entries
                .iter()
                .any(|e| !e.config.temporary && e.config.address == config.address)
        {
            return Ok(false);
        }
        self.check(&config)?;
        let now = Instant::now();
        if !config.temporary
            && let Some(previous) = self
                .entries
                .iter()
                .find(|e| {
                    e.config.temporary
                        && e.config.address == config.address
                        && !e.active_or_waking(now)
                })
                .map(|e| e.config.backend_id.clone())
        {
            self.disconnect(&previous, true)?;
        }
        if let Ok(entry) = self.entry_mut(&config.backend_id) {
            if !entry.config.same_endpoint(&config) {
                entry.cancel_reconnect_timer();
                entry.desired_online = false;
                entry.suppress_reconnect_on_offline = false;
                entry.waking_until = None;
                entry.reconnect_failures = 0;
                let previous = entry.session.take();
                let address = entry.config.address;
                entry.directory = config.directory("offline", "尚未连接。");
                entry.config = config;
                self.schedule(address, previous, None);
            } else {
                entry.directory.backends[0].name.clone_from(&config.name);
                entry.directory.backends[0].appearance = config.appearance.to_view();
                entry.config = config;
            }
        } else {
            self.entries.push(Entry {
                directory: config.directory("offline", "尚未连接。"),
                config,
                session: None,
                desired_online: false,
                suppress_reconnect_on_offline: false,
                waking_until: None,
                reconnect_failures: 0,
                reconnect_generation: 0,
                reconnect_task: None,
                pending_reconnect_restore: Vec::new(),
            });
        }
        Ok(true)
    }

    pub fn set_mapped_tray_icons(&mut self, id: &str, icons: Vec<String>) {
        if let Ok(entry) = self.entry_mut(id) {
            entry.config.mapped_tray_icons = icons;
        }
    }

    pub fn set_ignored_auto_map_apps(&mut self, id: &str, apps: Vec<String>) {
        if let Ok(entry) = self.entry_mut(id) {
            entry.config.ignored_auto_map_apps = apps;
        }
    }

    pub fn set_allow_audio(
        &mut self,
        id: &str,
        allowed: bool,
    ) -> Result<Option<RemoteSession>, String> {
        let entry = self.entry_mut(id)?;
        entry.config.allow_audio = allowed;
        Ok(entry.session.clone())
    }

    pub fn set_allow_microphone(
        &mut self,
        id: &str,
        allowed: bool,
    ) -> Result<Option<RemoteSession>, String> {
        let entry = self.entry_mut(id)?;
        entry.config.allow_microphone = allowed;
        Ok(entry.session.clone())
    }

    pub fn live_sessions(&self) -> Vec<RemoteSession> {
        self.entries
            .iter()
            .filter_map(|entry| entry.session.clone())
            .collect()
    }

    pub fn set_desired_online(&mut self, id: &str, desired: bool) -> Result<(), String> {
        let entry = self.entry_mut(id)?;
        entry.desired_online = desired;
        if desired {
            entry.suppress_reconnect_on_offline = false;
            entry.reconnect_failures = 0;
        } else {
            entry.waking_until = None;
            entry.cancel_reconnect_timer();
        }
        Ok(())
    }

    /// Marks that session control is being returned to the remote machine so
    /// the impending session disconnect does not trigger background auto-reconnect.
    pub fn mark_local_return(&mut self, id: &str) {
        if let Ok(entry) = self.entry_mut(id) {
            entry.desired_online = false;
            entry.suppress_reconnect_on_offline = true;
            entry.waking_until = None;
            entry.reconnect_failures = 0;
            entry.cancel_reconnect_timer();
        }
    }

    pub fn set_reconnect_task(
        &mut self,
        id: &str,
        generation: u64,
        task: tauri::async_runtime::JoinHandle<()>,
    ) {
        if let Ok(entry) = self.entry_mut(id)
            && entry.desired_online
            && entry.reconnect_generation == generation
        {
            if let Some(previous) = entry.reconnect_task.replace(task) {
                previous.abort();
            }
        } else {
            task.abort();
        }
    }

    pub fn should_reconnect(&self, id: &str, generation: u64) -> bool {
        !self.closed
            && self.entry(id).is_ok_and(|entry| {
                entry.desired_online
                    && entry.reconnect_generation == generation
                    && !entry.connected_or_starting()
            })
    }

    /// Returns desired-online remotes that are currently offline waiting on a
    /// backoff timer, cancelling their sleep so launcher activation retries now.
    pub fn take_immediate_reconnects(&mut self) -> Vec<String> {
        if self.closed {
            return Vec::new();
        }
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if entry.desired_online && !entry.connected_or_starting() {
                entry.cancel_reconnect_timer();
                entry.reconnect_failures = 0;
                ids.push(entry.config.backend_id.clone());
            }
        }
        ids
    }

    pub fn allocate(&mut self) -> Result<Attempt, String> {
        self.next_attempt = self.next_attempt.checked_add(1).ok_or("连接标识已耗尽。")?;
        Ok(Attempt(self.next_attempt))
    }

    pub fn begin(&mut self, id: &str, session: RemoteSession) -> Result<(), String> {
        let entry = self.entry_mut(id)?;
        entry.cancel_reconnect_timer();
        let address = entry.config.address;
        let now = Instant::now();
        entry.directory = if entry.waking_until.is_some_and(|until| now < until) {
            entry
                .config
                .directory("connecting", "正在等待远端独占会话就绪…")
        } else {
            entry.waking_until = None;
            entry.config.initial_directory()
        };
        let previous = entry.session.replace(session.clone());
        self.schedule(address, previous, Some(session));
        Ok(())
    }

    pub fn disconnect(&mut self, id: &str, remove: bool) -> Result<(), String> {
        let entry = self.entry_mut(id)?;
        entry.desired_online = false;
        entry.suppress_reconnect_on_offline = false;
        entry.waking_until = None;
        entry.reconnect_failures = 0;
        entry.pending_reconnect_restore.clear();
        entry.cancel_reconnect_timer();
        entry.directory = entry.config.directory("offline", "已断开连接。");
        let address = entry.config.address;
        let previous = entry.session.take();
        if remove {
            self.entries.retain(|e| e.config.backend_id != id);
        }
        self.schedule(address, previous, None);
        Ok(())
    }

    pub fn disconnect_all(&mut self) -> usize {
        let now = Instant::now();
        let active_ids: Vec<String> = self
            .entries
            .iter()
            .filter(|entry| entry.desired_online || entry.active_or_waking(now))
            .map(|entry| entry.config.backend_id.clone())
            .collect();
        for id in &active_ids {
            let _ = self.disconnect(id, false);
        }
        active_ids.len()
    }

    pub fn tray_items(&self) -> Vec<crate::tray_menu::TrayRemoteItem> {
        let now = Instant::now();
        self.entries
            .iter()
            .map(|entry| {
                let duplicate_name = self.entries.iter().any(|other| {
                    other.config.backend_id != entry.config.backend_id
                        && other.config.name == entry.config.name
                });
                let label = if duplicate_name {
                    format!("{} · {}", entry.config.name, entry.config.address)
                } else {
                    entry.config.name.clone()
                };
                let audio_allowed = entry
                    .directory
                    .backends
                    .first()
                    .and_then(|b| b.session_audio.as_ref())
                    .filter(|a| a.supported)
                    .map(|a| a.allowed);
                let mic = entry
                    .directory
                    .backends
                    .first()
                    .and_then(|b| b.session_microphone.as_ref())
                    .filter(|m| m.supported)
                    .map(|m| crate::tray_menu::TrayRemoteMic {
                        allowed: m.allowed,
                        capturing: m.capturing,
                    });
                crate::tray_menu::TrayRemoteItem {
                    id: entry.config.backend_id.clone(),
                    label,
                    active: entry.desired_online || entry.active_or_waking(now),
                    audio_allowed,
                    mic,
                }
            })
            .collect()
    }

    fn schedule(
        &mut self,
        address: SocketAddr,
        previous: Option<RemoteSession>,
        next: Option<RemoteSession>,
    ) {
        if previous.is_none() && next.is_none() {
            return;
        }
        let mut work = Transition {
            retired: previous.and_then(|s| s.retire()),
            next,
        };
        self.lifecycle.retain(|_, worker| {
            matches!(
                worker.stopped.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        });
        if self
            .lifecycle
            .get(&address)
            .is_some_and(|worker| worker.replace(&mut work))
        {
            return;
        }
        if work.retired.is_some() || work.next.is_some() {
            self.lifecycle.insert(address, Worker::start(work));
        }
    }

    pub fn observe(&mut self, id: &str, attempt: Attempt, directory: Directory) -> ObserveOutcome {
        self.observe_at(id, attempt, directory, Instant::now())
    }

    pub(super) fn observe_at(
        &mut self,
        id: &str,
        attempt: Attempt,
        mut directory: Directory,
        now: Instant,
    ) -> ObserveOutcome {
        let closed = self.closed;
        let Ok(entry) = self.entry_mut(id) else {
            return ObserveOutcome {
                changed: false,
                reconnect: None,
                restore_windows: None,
            };
        };
        if entry.session.as_ref().map(RemoteSession::attempt) != Some(attempt) {
            return ObserveOutcome {
                changed: false,
                reconnect: None,
                restore_windows: None,
            };
        }
        // Name and appearance changes do not require reconnecting an authenticated session.
        directory.backends[0].name.clone_from(&entry.config.name);
        directory.backends[0].appearance = entry.config.appearance.to_view();
        if entry.directory == directory {
            return ObserveOutcome {
                changed: false,
                reconnect: None,
                restore_windows: None,
            };
        }
        let status = directory.backends[0].status.clone();
        let description = directory.backends[0].description.clone();
        entry.directory = directory;
        let mut restore_windows = None;
        if status == "online" {
            entry.reconnect_failures = 0;
            entry.suppress_reconnect_on_offline = false;
            entry.waking_until = None;
            if !entry.pending_reconnect_restore.is_empty()
                && let Some(session) = entry.session.as_ref().filter(|s| s.has_directory())
            {
                let snapshots = std::mem::take(&mut entry.pending_reconnect_restore);
                restore_windows = Some((session.clone(), snapshots));
            }
        } else if is_local_return_status(&status, &description) {
            entry.reconnect_failures = 0;
            entry.desired_online = false;
            entry.suppress_reconnect_on_offline = true;
            entry.waking_until = None;
            entry.pending_reconnect_restore.clear();
            entry.cancel_reconnect_timer();
        } else if status == "restricted" {
            entry.reconnect_failures = 0;
            entry.waking_until = None;
        }
        let mut reconnect = None;
        if status == "offline" {
            // Disconnection is terminal for this attempt. Even a queued directory
            // with the same wire session/connection IDs may no longer regrant it.
            let address = entry.config.address;
            let previous = entry.session.take();
            if entry.suppress_reconnect_on_offline {
                entry.suppress_reconnect_on_offline = false;
                entry.desired_online = false;
                entry.waking_until = None;
                entry.reconnect_failures = 0;
                entry.pending_reconnect_restore.clear();
                entry.cancel_reconnect_timer();
                entry.directory.backends[0].description = "已将会话控制权交还给远端电脑。".into();
            } else if let Some(friendly) = permanent_disconnect_message(&description) {
                entry.desired_online = false;
                entry.waking_until = None;
                entry.reconnect_failures = 0;
                entry.pending_reconnect_restore.clear();
                entry.cancel_reconnect_timer();
                if !friendly.is_empty() {
                    entry.directory.backends[0].description = friendly.into();
                }
            } else if entry.desired_online && !closed {
                if entry.pending_reconnect_restore.is_empty()
                    && let Some(prev) = &previous
                {
                    entry.pending_reconnect_restore = prev.snapshot_mapped_windows();
                }
                entry.cancel_reconnect_timer();
                if is_exclusive_wakeup_reason(&description) {
                    entry.waking_until = Some(now + EXCLUSIVE_WAKEUP_GRACE);
                    entry.reconnect_failures = 0;
                    entry.directory = entry
                        .config
                        .directory("connecting", "正在唤醒远端独占会话…");
                    reconnect = Some((entry.reconnect_generation, EXCLUSIVE_WAKEUP_POLL_DELAY));
                } else if entry.waking_until.is_some_and(|until| now < until) {
                    entry.reconnect_failures = 0;
                    entry.directory = entry
                        .config
                        .directory("connecting", "正在等待远端独占会话就绪…");
                    reconnect = Some((entry.reconnect_generation, EXCLUSIVE_WAKEUP_POLL_DELAY));
                } else {
                    entry.waking_until = None;
                    let index =
                        (entry.reconnect_failures as usize).min(RECONNECT_BACKOFF_MS.len() - 1);
                    let delay = Duration::from_millis(RECONNECT_BACKOFF_MS[index]);
                    entry.reconnect_failures = entry.reconnect_failures.saturating_add(1);
                    reconnect = Some((entry.reconnect_generation, delay));
                }
            } else {
                entry.waking_until = None;
                entry.pending_reconnect_restore.clear();
            }
            self.schedule(address, previous, None);
        }
        ObserveOutcome {
            changed: true,
            reconnect,
            restore_windows,
        }
    }

    pub fn aggregate(&self) -> Directory {
        let mut directory = Directory::empty_remote();
        for entry in &self.entries {
            let item = &entry.directory;
            directory.backends.extend_from_slice(&item.backends);
            directory.applications.extend_from_slice(&item.applications);
            directory.windows.extend_from_slice(&item.windows);
            directory.displays.extend_from_slice(&item.displays);
            directory.tray_icons.extend_from_slice(&item.tray_icons);
            directory.mappings.extend_from_slice(&item.mappings);
            directory
                .desktop_retained_windows
                .extend_from_slice(&item.desktop_retained_windows);
            directory
                .media_sessions
                .extend_from_slice(&item.media_sessions);
        }
        directory
    }

    pub fn route<'a>(&self, token: &'a str) -> Result<(RemoteSession, &'a str), String> {
        let (attempt, local) = Attempt::split(token).ok_or("无效的远端目标。")?;
        let session = self
            .entries
            .iter()
            .filter_map(|e| e.session.as_ref())
            .find(|s| s.attempt() == attempt)
            .ok_or("远端连接已变化。")?;
        Ok((session.clone(), local))
    }

    pub fn close(&mut self) -> Vec<oneshot::Receiver<()>> {
        self.closed = true;
        for mut entry in std::mem::take(&mut self.entries) {
            entry.desired_online = false;
            entry.cancel_reconnect_timer();
            self.schedule(entry.config.address, entry.session, None);
        }
        std::mem::take(&mut self.lifecycle)
            .into_values()
            .map(|worker| worker.stopped)
            .collect()
    }
}

#[cfg(test)]
mod tests;
