use crate::{
    model::Directory,
    remote::{Attempt, RemoteConfig, RemoteSession},
};
use anyremote_debug_client::EmbeddedClient;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

pub(super) struct Entry {
    pub config: RemoteConfig,
    pub directory: Directory,
    pub session: Option<RemoteSession>,
}

impl Entry {
    pub fn connected_or_starting(&self) -> bool {
        self.session.is_some() && self.directory.backends[0].status != "offline"
    }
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
            && entry.connected_or_starting()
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
        if self.entries.iter().any(|other| {
            other.config.backend_id != id
                && other.config.address == entry.config.address
                && other.connected_or_starting()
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
        if !config.temporary
            && let Some(previous) = self
                .entries
                .iter()
                .find(|e| {
                    e.config.temporary
                        && e.config.address == config.address
                        && !e.connected_or_starting()
                })
                .map(|e| e.config.backend_id.clone())
        {
            self.disconnect(&previous, true)?;
        }
        if let Ok(entry) = self.entry_mut(&config.backend_id) {
            if !entry.config.same_endpoint(&config) {
                let previous = entry.session.take();
                let address = entry.config.address;
                entry.directory = config.directory("offline", "尚未连接。");
                entry.config = config;
                self.schedule(address, previous, None);
            } else {
                entry.directory.backends[0].name.clone_from(&config.name);
                entry.config = config;
            }
        } else {
            self.entries.push(Entry {
                directory: config.directory("offline", "尚未连接。"),
                config,
                session: None,
            });
        }
        Ok(true)
    }

    pub fn allocate(&mut self) -> Result<Attempt, String> {
        self.next_attempt = self.next_attempt.checked_add(1).ok_or("连接标识已耗尽。")?;
        Ok(Attempt(self.next_attempt))
    }

    pub fn begin(&mut self, id: &str, session: RemoteSession) -> Result<(), String> {
        let entry = self.entry_mut(id)?;
        let address = entry.config.address;
        entry.directory = entry.config.initial_directory();
        let previous = entry.session.replace(session.clone());
        self.schedule(address, previous, Some(session));
        Ok(())
    }

    pub fn disconnect(&mut self, id: &str, remove: bool) -> Result<(), String> {
        let entry = self.entry_mut(id)?;
        entry.directory = entry.config.directory("offline", "已断开连接。");
        let address = entry.config.address;
        let previous = entry.session.take();
        if remove {
            self.entries.retain(|e| e.config.backend_id != id);
        }
        self.schedule(address, previous, None);
        Ok(())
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

    pub fn observe(&mut self, id: &str, attempt: Attempt, mut directory: Directory) -> bool {
        let Ok(entry) = self.entry_mut(id) else {
            return false;
        };
        if entry.session.as_ref().map(RemoteSession::attempt) != Some(attempt) {
            return false;
        }
        // A name change does not require reconnecting an authenticated session.
        directory.backends[0].name.clone_from(&entry.config.name);
        if entry.directory == directory {
            return false;
        }
        entry.directory = directory;
        if entry.directory.backends[0].status == "offline" {
            // Disconnection is terminal for this attempt. Even a queued directory
            // with the same wire session/connection IDs may no longer regrant it.
            let address = entry.config.address;
            let previous = entry.session.take();
            self.schedule(address, previous, None);
        }
        true
    }

    pub fn aggregate(&self) -> Directory {
        let mut directory = Directory::empty_remote();
        for entry in &self.entries {
            let item = &entry.directory;
            directory.backends.extend_from_slice(&item.backends);
            directory.applications.extend_from_slice(&item.applications);
            directory.windows.extend_from_slice(&item.windows);
            directory.displays.extend_from_slice(&item.displays);
            directory.mappings.extend_from_slice(&item.mappings);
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
        for entry in std::mem::take(&mut self.entries) {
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
