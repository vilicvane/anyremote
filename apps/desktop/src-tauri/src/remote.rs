//! Projects authenticated Windows host state into the launcher's directory.
//! The native session owns the connection, video surface, input and attachment.
pub(crate) mod assets;
mod commands;
pub(crate) mod exchange;
mod file_drop;
mod launch;
mod microphone;
mod presentation;
use crate::model::{
    Application, Backend, Capabilities, Directory, Mapping, RemoteDisplay, RemoteWindow,
};
use anyremote_debug_client::{EmbeddedClient, EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent};
use anyremote_session::{Attachment, WindowAssetKind, WindowRole};
use assets::{AssetReads, AssetTarget};
pub(crate) use presentation::PresentedView;
use presentation::Target;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::Display,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

/// The launcher may see identical wire IDs from different peers or after a restart.
/// Only a live local connection attempt can resolve its own public tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Attempt(pub u64);

impl Attempt {
    fn bind(self, local: impl Display) -> String {
        format!("r{}-{local}", self.0)
    }

    pub(crate) fn split(token: &str) -> Option<(Self, &str)> {
        let (scope, local) = token.strip_prefix('r')?.split_once('-')?;
        let attempt: u64 = scope.parse().ok()?;
        (attempt > 0
            && scope.as_bytes().first()?.is_ascii_digit()
            && !scope.starts_with('0')
            && !local.is_empty())
        .then_some((Self(attempt), local))
    }

    fn window(self, session: u64, connection: u64, window: u64) -> String {
        self.bind(format_args!("w-{session}-{connection}-{window}"))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RemoteConfig {
    pub(crate) address: SocketAddr,
    identity: PathBuf,
    software: bool,
    pub(crate) backend_id: String,
    pub(crate) name: String,
    pub(crate) temporary: bool,
    pub(crate) mapped_tray_icons: Vec<String>,
}

impl RemoteConfig {
    pub(crate) fn profile(
        id: String,
        name: String,
        address: SocketAddr,
        identity: PathBuf,
    ) -> Self {
        Self {
            address,
            identity,
            software: false,
            backend_id: id,
            name,
            temporary: false,
            mapped_tray_icons: Vec::new(),
        }
    }

    pub(crate) fn with_mapped_tray_icons(mut self, mapped_tray_icons: Vec<String>) -> Self {
        self.mapped_tray_icons = mapped_tray_icons;
        self
    }

    pub(crate) fn same_endpoint(&self, other: &Self) -> bool {
        self.address == other.address
            && self.identity == other.identity
            && self.software == other.software
    }

    pub(crate) fn from_env() -> Result<Option<Self>, String> {
        let address = std::env::var_os("ANYREMOTE_REMOTE_ADDRESS");
        let identity = std::env::var_os("ANYREMOTE_REMOTE_IDENTITY");
        let software = std::env::var_os("ANYREMOTE_REMOTE_SOFTWARE");
        if address.is_none() && identity.is_none() && software.is_none() {
            return Ok(None);
        }
        let address: SocketAddr = address
            .as_deref()
            .and_then(|value| value.to_str())
            .and_then(|value| value.parse().ok())
            .filter(|address: &SocketAddr| address.port() != 0)
            .ok_or("ANYREMOTE_REMOTE_ADDRESS 必须是 IP:端口。")?;
        let identity = identity
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .ok_or("需要在 ANYREMOTE_REMOTE_IDENTITY 中指定客户端身份文件。")?;
        let software = match software.as_deref().map(|value| value.to_str()) {
            None | Some(Some("0")) => false,
            Some(Some("1")) => true,
            _ => return Err("ANYREMOTE_REMOTE_SOFTWARE 仅支持 0 或 1。".into()),
        };
        let backend_id = format!(
            "windows-{:x}",
            Sha256::digest(address.to_string().as_bytes())
        );
        Ok(Some(Self {
            address,
            identity,
            software,
            backend_id,
            name: "Windows Remote".into(),
            temporary: true,
            mapped_tray_icons: Vec::new(),
        }))
    }

    pub(crate) fn directory(&self, status: &str, description: &str) -> Directory {
        Directory {
            backends: vec![Backend {
                id: self.backend_id.clone(),
                name: self.name.clone(),
                hostname: self.address.to_string(),
                description: description.into(),
                status: status.into(),
                latency_ms: None,
                commands: Default::default(),
                tray_state: Default::default(),
                exchange: None,
                microphone: None,
            }],
            ..Directory::empty_remote()
        }
    }

    pub(crate) fn initial_directory(&self) -> Directory {
        self.directory("connecting", "正在连接 Windows Remote…")
    }

    #[cfg(test)]
    fn project(&self, attempt: Attempt, source: &EmbeddedDirectory) -> Directory {
        self.project_state(attempt, source, &std::collections::BTreeSet::new(), None)
    }

    #[cfg(test)]
    fn project_with_tray(
        &self,
        attempt: Attempt,
        source: &EmbeddedDirectory,
        enabled_tray_icons: &std::collections::BTreeSet<String>,
    ) -> Directory {
        self.project_state(attempt, source, enabled_tray_icons, None)
    }

    fn project_state(
        &self,
        attempt: Attempt,
        source: &EmbeddedDirectory,
        enabled_tray_icons: &std::collections::BTreeSet<String>,
        presented_attachments: Option<&std::collections::BTreeSet<u64>>,
    ) -> Directory {
        let (Some(session), Some(connection)) = (source.session_id, source.connection_id) else {
            return self.initial_directory();
        };
        let mut directory = if source.remote_allowed {
            self.directory("online", "")
        } else {
            self.directory("restricted", commands::session_status(source))
        };
        let source_apps: BTreeMap<_, _> = source.apps.iter().map(|app| (app.app_id, app)).collect();
        let mut launcher_windows = BTreeMap::new();
        let mut apps = BTreeMap::new();
        for info in source
            .windows
            .iter()
            .filter(|info| {
                info.role == WindowRole::Independent
                    && !info.transient_popup
                    && (info.visible || info.minimized)
            })
        {
            let source_app = source_apps.get(&info.app_id).copied();
            if let Some(launcher) = source_app.and_then(|app| app.launcher_id.as_deref()) {
                // Prefer the focused window's current icon. A stable native ID
                // breaks ties when several instances or windows are available.
                let rank = (!info.foreground, info.minimized, info.window_id);
                let best = launcher_windows.entry(launcher).or_insert(rank);
                *best = rank.min(*best);
            }
            let app = apps.entry(info.app_id).or_insert_with(|| {
                let name = source_app
                    .filter(|app| !app.label.is_empty())
                    .map(|app| app.label.clone())
                    .or_else(|| {
                        info.app_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| format!("Windows 进程 {}", info.process_id));
                Application {
                    id: attempt.bind(app_id(session, info.app_id)),
                    backend_id: self.backend_id.clone(),
                    name,
                    kind: "generic".into(),
                    icon_url: None,
                    capabilities: Capabilities {
                        media: false,
                        progress: false,
                    },
                }
            });
            let id = attempt.window(session, connection, info.window_id);
            let attached_id = source
                .remote_allowed
                .then(|| {
                    source.attachments.iter().find_map(|a| {
                        (a.connection_id == connection
                            && a.target.window_id() == Some(info.window_id))
                        .then_some(a.id)
                    })
                })
                .flatten();
            let (is_mapped, is_opening) = match (attached_id, presented_attachments) {
                (Some(aid), Some(presented)) => {
                    let ready = presented.contains(&aid);
                    (ready, !ready)
                }
                (Some(_), None) => (true, false),
                (None, _) => (false, false),
            };
            if is_mapped {
                directory.mappings.push(Mapping {
                    window_id: id.clone(),
                });
            }
            directory.windows.push(RemoteWindow {
                id,
                application_id: app.id.clone(),
                title: if info.title.is_empty() {
                    app.name.clone()
                } else {
                    info.title.clone()
                },
                subtitle: String::new(),
                opening: is_opening,
                thumbnail: None,
                progress: None,
            });
        }
        let mut commands = commands::project(source, attempt, session, connection);
        if source.remote_allowed {
            commands.launcher_windows = launcher_windows
                .into_iter()
                .map(|(launcher, (_, _, window))| {
                    (
                        attempt.bind(format_args!("launch-{session}-{connection}-{launcher}")),
                        attempt.window(session, connection, window),
                    )
                })
                .collect();
        }
        directory.backends[0].commands = commands;
        directory.applications = apps.into_values().collect();
        if source.remote_allowed
            && let Some(attachment) = source.exchange_attachment
        {
            let target_id = source
                .mapped_window
                .map(|id| format!("w-{session}-{connection}-{id}"))
                .or_else(|| {
                    source
                        .mapped_display
                        .map(|id| format!("d-{session}-{connection}-{id}"))
                });
            directory.backends[0].exchange =
                target_id.map(|target_id| crate::model::ExchangeTarget {
                    target_id: attempt.bind(target_id),
                    token: attempt.bind(format_args!("x-{session}-{connection}-{attachment}")),
                });
        }
        directory.backends[0].microphone = microphone::target(source, attempt, session, connection);
        directory.displays = source
            .displays
            .iter()
            .map(|display| RemoteDisplay {
                id: Target::Display(display.display_id).token(attempt, session, connection),
                backend_id: self.backend_id.clone(),
                name: display.name.clone(),
                width: display.bounds[2].abs_diff(display.bounds[0]),
                height: display.bounds[3].abs_diff(display.bounds[1]),
                primary: display.primary,
                mapped: source.mapped_display == Some(display.display_id),
            })
            .collect();
        if source.remote_allowed && source.tray_icons_supported {
            use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
            match &source.tray_icons {
                None => {
                    directory.backends[0].tray_state = crate::model::TrayCatalogState::Loading;
                }
                Some(icons) => {
                    directory.backends[0].tray_state = crate::model::TrayCatalogState::Ready;
                    directory.tray_icons = icons
                        .iter()
                        .map(|icon| crate::model::RemoteTrayIcon {
                            id: attempt
                                .bind(format_args!("tray-{session}-{connection}-{}", icon.icon_id)),
                            backend_id: self.backend_id.clone(),
                            source_id: icon.icon_id.clone(),
                            title: icon.title.clone(),
                            app_name: icon.app_name.clone(),
                            icon_url: icon
                                .icon_png
                                .as_ref()
                                .map(|b| format!("data:image/png;base64,{}", BASE64.encode(b))),
                            mapped: enabled_tray_icons.contains(&icon.icon_id),
                        })
                        .collect();
                }
            }
        }
        directory
    }
}

fn app_id(session: u64, application: u64) -> String {
    format!("app-{session}-{application}")
}

type Completion = oneshot::Sender<Result<(), String>>;

struct PendingMapping {
    id: u64,
    grant: Option<launch::Grant>,
    done: Completion,
}

#[derive(Default)]
struct Observation {
    connection: Option<(u64, u64)>,
    allowed: bool,
    launcher_icons: bool,
    launchers: std::collections::BTreeSet<String>,
    offline: bool,
    attachments: Vec<Attachment>,
    selected: Option<u64>,
    next_id: u64,
    pending: Option<PendingMapping>,
    reads: AssetReads,
    launcher_icon_cache: std::collections::HashMap<String, anyremote_session::WindowAsset>,
    presented_attachments: std::collections::BTreeSet<u64>,
    exchange_attachment: Option<u64>,
    transfer: Option<exchange::Transfer>,
    file_drop: file_drop::State,
    microphone: microphone::Observation,
    launch: launch::Observation,
    presentation: presentation::Observation,
    /// User's persisted opt-in set of remote tray icon IDs; preserved across
    /// disconnects, reconnects, and temporary remote app restarts.
    desired_tray_icons: std::collections::BTreeSet<String>,
    /// Currently active subset (`desired_tray_icons ∩ live source.tray_icons`),
    /// cleared immediately when offline or restricted (Record 98).
    enabled_tray_icons: std::collections::BTreeSet<String>,
    /// Last `SetTrayIconWatch` list transmitted on the current connection.
    synced_tray_watch: Option<Vec<String>>,
    desktop_saved_windows: Vec<u64>,
    last_source: Option<EmbeddedDirectory>,
}

struct Observer {
    config: RemoteConfig,
    attempt: Attempt,
    retired: std::sync::atomic::AtomicBool,
    runtime: std::sync::Weak<Mutex<Runtime>>,
    observed: Mutex<Observation>,
    publish: Box<dyn Fn(Directory) + Send + Sync>,
    invalidate: Box<dyn Fn(String, WindowAssetKind) + Send + Sync>,
}

impl Observation {
    fn accepts_launcher(&self, id: &str) -> bool {
        self.launchers.contains(id) || self.launch.accepts_launcher_id(id)
    }

    fn accepts_launcher_icon(&self, id: &str) -> bool {
        self.launchers.contains(id) || self.launch.accepts_launcher_icon_id(id)
    }
}

impl Observer {
    fn presentation(
        &self,
        session: u64,
        connection: u64,
        attachment: u64,
        frame: presentation::Frame,
    ) {
        let newly_presented = {
            let mut observed = self.observed.lock().unwrap();
            if !observed.allowed || observed.connection != Some((session, connection)) {
                return;
            }
            let admitted = observed.attachments.iter().any(|a| {
                a.connection_id == connection
                    && a.id == attachment
                    && frame.target.matches(a.target)
            });
            let is_ready_window = matches!(frame.target, Target::Window(_))
                && matches!(
                    frame.state,
                    anyremote_debug_client::WindowPresentation::Ready { .. }
                );
            observed.presentation.event(attachment, frame, admitted);
            if is_ready_window && admitted && observed.presented_attachments.insert(attachment) {
                observed.last_source.as_ref().map(|source| {
                    self.config.project_state(
                        self.attempt,
                        source,
                        &observed.enabled_tray_icons,
                        Some(&observed.presented_attachments),
                    )
                })
            } else {
                None
            }
        };
        if let Some(projected) = newly_presented {
            (self.publish)(projected);
        }
    }

    fn disconnected(&self, reason: &str) {
        {
            let mut observed = self.observed.lock().unwrap();
            if self.retired.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            observed.connection = None;
            observed.attachments.clear();
            observed.selected = None;
            observed.allowed = false;
            observed.launcher_icons = false;
            observed.launchers.clear();
            observed.launcher_icon_cache.clear();
            observed.presented_attachments.clear();
            observed.exchange_attachment = None;
            observed.file_drop.update(None);
            observed.transfer = None;
            observed.microphone.clear();
            observed.launch.clear();
            observed.enabled_tray_icons.clear();
            observed.synced_tray_watch = None;
            observed.desktop_saved_windows.clear();
            observed.last_source = None;
            observed.presentation.invalidate("远端连接已断开。");
            observed.reads.clear();
            if let Some(pending) = observed.pending.take() {
                let _ = pending.done.send(Err(reason.into()));
            }
            if observed.offline {
                return;
            }
            observed.offline = true;
        }
        file_drop::refresh(None);
        (self.publish)(self.config.directory("offline", reason));
    }

    fn event(self: &Arc<Self>, event: EmbeddedEvent) {
        if self.retired.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        match event {
            EmbeddedEvent::Directory(source) => {
                let mut observed = self.observed.lock().unwrap();
                if self.retired.load(std::sync::atomic::Ordering::Acquire)
                    || (observed.offline && !source.connected)
                {
                    return;
                }
                observed.offline = false;
                let connection = source
                    .session_id
                    .zip(source.connection_id)
                    .filter(|_| source.connected);
                let grant = launch::Grant::from_directory(&source);
                let connection_changed = connection != observed.connection;
                let authority_changed = connection_changed || grant != observed.launch.grant;
                let previous_selection = observed.selected;
                observed.presentation.directory(
                    &source,
                    previous_selection,
                    authority_changed,
                    grant,
                );
                if authority_changed {
                    observed.reads.clear();
                    observed.launcher_icon_cache.clear();
                    observed.presented_attachments.clear();
                    observed.desktop_saved_windows.clear();
                }
                if let Some(pending) = observed.pending.take_if(|p| {
                    connection_changed
                        || p.grant
                            .is_some_and(|g| !source.remote_allowed || grant != g)
                }) {
                    let _ = pending.done.send(Err("远端连接或授权已变化。".into()));
                }
                if connection_changed {
                    observed.launch.clear();
                    observed.enabled_tray_icons.clear();
                    observed.synced_tray_watch = None;
                    observed.desktop_saved_windows.clear();
                }
                let mut tray_watch_sync = None;
                if !source.remote_allowed || !source.tray_icons_supported {
                    observed.enabled_tray_icons.clear();
                    observed.synced_tray_watch = None;
                } else if let Some(icons) = &source.tray_icons {
                    let active: std::collections::BTreeSet<String> = observed
                        .desired_tray_icons
                        .iter()
                        .filter(|id| icons.iter().any(|i| &i.icon_id == *id))
                        .cloned()
                        .collect();
                    observed.enabled_tray_icons = active;
                    let watch_list: Vec<String> =
                        observed.enabled_tray_icons.iter().cloned().collect();
                    let needs_sync = (!watch_list.is_empty()
                        || observed.synced_tray_watch.is_some())
                        && observed.synced_tray_watch.as_deref() != Some(watch_list.as_slice());
                    if needs_sync && let Some((_, conn)) = connection {
                        observed.next_id = observed.next_id.wrapping_add(1).max(1);
                        tray_watch_sync = Some((observed.next_id, conn, watch_list));
                    }
                }
                observed.connection = connection;
                observed.allowed = source.remote_allowed;
                observed.launcher_icons = source.launcher_icons;
                observed.launchers = source.launchers.iter().map(|l| l.id.clone()).collect();
                observed.attachments.clone_from(&source.attachments);
                observed.selected = source.selected_attachment;
                if observed.exchange_attachment != source.exchange_attachment
                    || !source.remote_allowed
                {
                    observed.transfer = None;
                }
                observed.exchange_attachment = source.exchange_attachment;
                let grant = file_drop::Grant::from_directory(&source);
                let drop_key = grant.as_ref().map(|g| g.key);
                let drop_changed = observed.file_drop.update(grant);
                observed.microphone.observe(&source);
                observed.launch.observe(&source);
                let Observation {
                    reads,
                    launcher_icon_cache,
                    presented_attachments,
                    presentation,
                    launch,
                    ..
                } = &mut *observed;
                reads.retain(|_, read| {
                    source.remote_allowed
                        && match &read.target {
                            AssetTarget::Window(window, _) => source.windows.iter().any(|w| {
                                w.window_id == *window
                                    && w.role == WindowRole::Independent
                                    && !w.transient_popup
                                    && (w.visible || w.minimized)
                            }),
                            AssetTarget::LauncherIcon(launcher) => {
                                source.launcher_icons
                                    && (source.launchers.iter().any(|l| l.id == *launcher)
                                        || launch.accepts_launcher_icon_id(launcher))
                            }
                        }
                });
                launcher_icon_cache.retain(|launcher, _| {
                    source.remote_allowed
                        && source.launcher_icons
                        && (source.launchers.iter().any(|l| l.id == *launcher)
                            || launch.accepts_launcher_icon_id(launcher))
                });
                presented_attachments.retain(|id| {
                    source.remote_allowed && source.attachments.iter().any(|a| a.id == *id)
                });
                for a in &source.attachments {
                    if Some(a.connection_id) == source.connection_id
                        && let Some(window_id) = a.target.window_id()
                        && presentation.has_ready_frame(Target::Window(window_id), a.id)
                    {
                        presented_attachments.insert(a.id);
                    }
                }
                observed.last_source = Some((*source).clone());
                let projected = self.config.project_state(
                    self.attempt,
                    &source,
                    &observed.enabled_tray_icons,
                    Some(&observed.presented_attachments),
                );
                drop(observed);
                if let Some((sync_id, conn, watch_list)) = tray_watch_sync {
                    self.dispatch_tray_watch_sync(sync_id, conn, watch_list);
                }
                if drop_changed {
                    file_drop::refresh(drop_key);
                }
                (self.publish)(projected);
            }
            EmbeddedEvent::WindowPresentation {
                session_id,
                connection_id,
                attachment,
                window_id,
                generation,
                state,
            } => self.presentation(
                session_id,
                connection_id,
                attachment,
                presentation::Frame {
                    target: Target::Window(window_id),
                    generation,
                    last_ready_generation: None,
                    display_revision: None,
                    state,
                },
            ),
            EmbeddedEvent::DisplayPresentation {
                session_id,
                connection_id,
                attachment,
                display_id,
                revision,
                generation,
                state,
            } => self.presentation(
                session_id,
                connection_id,
                attachment,
                presentation::Frame {
                    target: Target::Display(display_id),
                    generation,
                    last_ready_generation: None,
                    display_revision: Some(revision),
                    state,
                },
            ),
            EmbeddedEvent::Reply { id, result } => {
                let mut observed = self.observed.lock().unwrap();
                if let Err(reason) = &result {
                    observed.launch.fail(id, reason);
                }
                if let Some(transfer) = observed.transfer.take_if(|transfer| transfer.id == id) {
                    let _ = transfer.done.send(result);
                } else if let Some((_, done)) =
                    observed.microphone.pending.take_if(|item| item.0 == id)
                {
                    let _ = done.send(result);
                } else if let Some(read) = observed.reads.remove(&id) {
                    let _ = read.done.send(Some(Err(result
                        .err()
                        .unwrap_or_else(|| "未收到远端窗口资产。".into()))));
                } else if let Some(pending) = observed.pending.take_if(|pending| pending.id == id) {
                    let _ = pending.done.send(result);
                }
            }
            EmbeddedEvent::ApplicationSearchResults {
                id,
                connection_id,
                applications,
                truncated,
            } => {
                let mut observed = self.observed.lock().unwrap();
                if let Some(session) = observed
                    .connection
                    .filter(|(_, c)| observed.allowed && *c == connection_id)
                {
                    observed
                        .launch
                        .searched(self.attempt, session, id, applications, truncated);
                }
            }
            EmbeddedEvent::AppLaunched {
                id,
                connection_id,
                app,
            } => {
                let mut observed = self.observed.lock().unwrap();
                if observed.allowed && observed.connection.is_some_and(|(_, c)| c == connection_id)
                {
                    observed.launch.launched(id, app.app_id, app.state);
                }
            }
            EmbeddedEvent::AppExited {
                connection_id,
                app_id,
                exit_code,
            } => {
                let mut observed = self.observed.lock().unwrap();
                if observed.connection.is_some_and(|(_, c)| c == connection_id) {
                    observed.launch.exited(app_id, exit_code);
                }
            }
            EmbeddedEvent::WindowAsset {
                id,
                connection_id,
                window_id,
                asset,
            } => {
                self.complete_asset(
                    id,
                    connection_id,
                    AssetTarget::Window(window_id, asset.kind()),
                    asset,
                );
            }
            EmbeddedEvent::LauncherIcon {
                id,
                connection_id,
                launcher_id,
                icon,
            } => {
                self.complete_asset(
                    id,
                    connection_id,
                    AssetTarget::LauncherIcon(launcher_id),
                    icon.map(anyremote_session::WindowAsset::Icon).unwrap_or(
                        anyremote_session::WindowAsset::Unavailable(WindowAssetKind::Icon),
                    ),
                );
            }
            EmbeddedEvent::WindowAttention {
                connection_id,
                window_id,
            } => {
                let connection = {
                    let state = self.observed.lock().unwrap();
                    state
                        .connection
                        .filter(|(_, current)| state.allowed && *current == connection_id)
                };
                if let Some((session, connection)) = connection {
                    crate::shell::request_remote_attention(
                        &self.attempt.window(session, connection, window_id),
                    );
                }
            }
            EmbeddedEvent::WindowAssetChanged {
                connection_id,
                window_id,
                kind,
            } => {
                let connection = {
                    let mut observed = self.observed.lock().unwrap();
                    let connection = observed
                        .connection
                        .filter(|(_, c)| observed.allowed && *c == connection_id);
                    if connection.is_some() {
                        observed
                            .reads
                            .retain(|_, read| read.target != AssetTarget::Window(window_id, kind));
                    }
                    connection
                };
                if let Some((session, current)) = connection {
                    (self.invalidate)(self.attempt.window(session, current, window_id), kind);
                }
            }
            EmbeddedEvent::Presenting {
                app_id: application,
                app_group_id,
                window_id,
                hwnd,
            } => {
                let connection = self.observed.lock().unwrap().connection;
                file_drop::bind(
                    hwnd,
                    connection.map(|(session, connection)| file_drop::Key {
                        session,
                        connection,
                        window: window_id,
                    }),
                    self,
                );
                if let Some((session, connection)) = connection {
                    let group_identity = app_group_id
                        .as_deref()
                        .map(|group| format!("group-{group}"))
                        .unwrap_or_else(|| app_id(session, application));
                    if let Err(error) = crate::shell::identify_remote_viewer(
                        hwnd,
                        &self.config.backend_id,
                        &group_identity,
                        Some(&self.attempt.window(session, connection, window_id)),
                        None,
                    ) {
                        diagnostic!("Cannot group remote viewer: {error}");
                    }
                }
            }
            EmbeddedEvent::PresentingDisplay { display_id, hwnd } => {
                file_drop::bind(hwnd, None, self);
                let display_key =
                    self.observed
                        .lock()
                        .unwrap()
                        .connection
                        .map(|(session, connection)| {
                            Target::Display(display_id).token(self.attempt, session, connection)
                        });
                if let Err(error) = crate::shell::identify_remote_viewer(
                    hwnd,
                    &self.config.backend_id,
                    "desktop",
                    None,
                    display_key.as_deref(),
                ) {
                    diagnostic!("Cannot group remote desktop: {error}");
                }
            }
            EmbeddedEvent::Disconnected(reason) => {
                diagnostic!(
                    "Remote backend {} ({}) disconnected: {reason}",
                    self.config.backend_id,
                    self.config.address
                );
                self.disconnected(&format!("Windows Remote 连接已断开：{reason}"))
            }
            EmbeddedEvent::Stopped(error) => {
                if let Some(error) = &error {
                    diagnostic!(
                        "Remote backend {} ({}) stopped with error: {error}",
                        self.config.backend_id,
                        self.config.address
                    );
                } else {
                    diagnostic!(
                        "Remote backend {} ({}) stopped cleanly",
                        self.config.backend_id,
                        self.config.address
                    );
                }
                // Initialization errors can originate in the identity file parser.
                // Keep its raw input and path out of the WebView snapshot.
                self.disconnected(if error.is_some() {
                    "Windows Remote 已停止，请检查客户端身份文件和图形设备后重试。"
                } else {
                    "Windows Remote 连接已关闭。"
                });
            }
        }
    }

    fn dispatch_tray_watch_sync(&self, sync_id: u64, connection: u64, watch_list: Vec<String>) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let sent = {
            let guard = runtime.lock().unwrap();
            match &guard.client {
                Some(client) => client
                    .desktop_action(
                        sync_id,
                        connection,
                        anyremote_debug_client::DesktopAction::SetTrayIconWatch(watch_list.clone()),
                    )
                    .is_ok(),
                None => false,
            }
        };
        if sent {
            let mut observed = self.observed.lock().unwrap();
            if observed.connection.is_some_and(|(_, c)| c == connection) {
                observed.synced_tray_watch = Some(watch_list);
            }
        }
    }

    fn flush_pending_tray_watch(&self) {
        let sync = {
            let mut observed = self.observed.lock().unwrap();
            let Some((_, conn)) = observed.connection else {
                return;
            };
            if !observed.allowed
                || observed
                    .last_source
                    .as_ref()
                    .is_none_or(|s| !s.tray_icons_supported || s.tray_icons.is_none())
            {
                return;
            }
            let watch_list: Vec<String> = observed.enabled_tray_icons.iter().cloned().collect();
            let needs_sync = (!watch_list.is_empty() || observed.synced_tray_watch.is_some())
                && observed.synced_tray_watch.as_deref() != Some(watch_list.as_slice());
            if !needs_sync {
                return;
            }
            observed.next_id = observed.next_id.wrapping_add(1).max(1);
            (observed.next_id, conn, watch_list)
        };
        self.dispatch_tray_watch_sync(sync.0, sync.1, sync.2);
    }
}

#[derive(Clone)]
pub(crate) struct RemoteSession {
    observer: Arc<Observer>,
    runtime: Arc<Mutex<Runtime>>,
    mapping_operation: Arc<tokio::sync::Mutex<()>>,
    thumbnail_slot: Arc<tokio::sync::Semaphore>,
    metadata_slots: Arc<tokio::sync::Semaphore>,
}

#[derive(Default)]
struct Runtime {
    client: Option<EmbeddedClient>,
    shutdown: bool,
}

impl RemoteSession {
    pub(crate) fn new(
        config: RemoteConfig,
        attempt: Attempt,
        publish: impl Fn(Directory) + Send + Sync + 'static,
        invalidate: impl Fn(String, WindowAssetKind) + Send + Sync + 'static,
    ) -> Self {
        let runtime = Arc::new(Mutex::default());
        let initial_desired: std::collections::BTreeSet<String> =
            config.mapped_tray_icons.iter().cloned().collect();
        let observer = Arc::new(Observer {
            config,
            attempt,
            retired: Default::default(),
            runtime: Arc::downgrade(&runtime),
            observed: Mutex::new(Observation {
                desired_tray_icons: initial_desired,
                ..Observation::default()
            }),
            publish: Box::new(publish),
            invalidate: Box::new(invalidate),
        });
        Self {
            observer,
            runtime,
            mapping_operation: Arc::default(),
            thumbnail_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            metadata_slots: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }

    pub(crate) fn attempt(&self) -> Attempt {
        self.observer.attempt
    }

    pub(crate) fn backend_id(&self) -> &str {
        &self.observer.config.backend_id
    }

    pub(crate) async fn set_tray_icon_mapped(
        &self,
        local: &str,
        mapped: bool,
    ) -> Result<(String, Vec<String>), String> {
        let (session, raw_icon_id, prev_desired, prev_enabled, watch_list, desired_list, projected) = {
            let mut observed = self.observer.observed.lock().unwrap();
            let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
            if !observed.allowed {
                return Err("远端当前不允许托盘操作。".into());
            }
            let raw_id = local
                .strip_prefix(&format!("tray-{session}-{connection}-"))
                .filter(|id| !id.is_empty())
                .ok_or("远端托盘图标或会话已变化。")?
                .to_owned();
            let Observation {
                last_source,
                desired_tray_icons,
                enabled_tray_icons,
                synced_tray_watch,
                presented_attachments,
                ..
            } = &mut *observed;
            let Some(source) = last_source.as_ref() else {
                return Err("远端托盘状态尚未就绪。".into());
            };
            if !source.tray_icons_supported {
                return Err("该远端不支持托盘图标映射。".into());
            }
            if mapped
                && !source
                    .tray_icons
                    .as_ref()
                    .is_some_and(|icons| icons.iter().any(|i| i.icon_id == raw_id))
            {
                return Err("所选远端托盘图标已不存在。".into());
            }
            let prev_desired = desired_tray_icons.contains(&raw_id);
            let prev_enabled = enabled_tray_icons.contains(&raw_id);
            if mapped {
                desired_tray_icons.insert(raw_id.clone());
                enabled_tray_icons.insert(raw_id.clone());
            } else {
                desired_tray_icons.remove(&raw_id);
                enabled_tray_icons.remove(&raw_id);
            }
            let watch_list: Vec<String> = enabled_tray_icons.iter().cloned().collect();
            let desired_list: Vec<String> = desired_tray_icons.iter().cloned().collect();
            *synced_tray_watch = Some(watch_list.clone());
            let projected = self.observer.config.project_state(
                self.attempt(),
                source,
                enabled_tray_icons,
                Some(presented_attachments),
            );
            (
                (session, connection),
                raw_id,
                prev_desired,
                prev_enabled,
                watch_list,
                desired_list,
                projected,
            )
        };

        (self.observer.publish)(projected);
        let result = self
            .mapping_step(session, None, |client, id| {
                client.desktop_action(
                    id,
                    session.1,
                    anyremote_debug_client::DesktopAction::SetTrayIconWatch(watch_list),
                )
            })
            .await;

        if let Err(error) = result {
            let rollback = {
                let mut observed = self.observer.observed.lock().unwrap();
                if prev_desired {
                    observed.desired_tray_icons.insert(raw_icon_id.clone());
                } else {
                    observed.desired_tray_icons.remove(&raw_icon_id);
                }
                if prev_enabled {
                    observed.enabled_tray_icons.insert(raw_icon_id);
                } else {
                    observed.enabled_tray_icons.remove(&raw_icon_id);
                }
                observed.synced_tray_watch = None;
                observed.last_source.as_ref().map(|source| {
                    self.observer.config.project_state(
                        self.attempt(),
                        source,
                        &observed.enabled_tray_icons,
                        Some(&observed.presented_attachments),
                    )
                })
            };
            if let Some(dir) = rollback {
                (self.observer.publish)(dir);
            }
            return Err(error);
        }
        Ok((self.backend_id().to_owned(), desired_list))
    }

    pub(crate) async fn activate_tray_icon(
        &self,
        local: &str,
        action: anyremote_session::TrayIconAction,
    ) -> Result<Option<(String, bool)>, String> {
        let (session, raw_icon_id, in_desktop, prior_visible) = {
            let observed = self.observer.observed.lock().unwrap();
            let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
            if !observed.allowed {
                return Err("远端当前不允许托盘操作。".into());
            }
            let raw_id = local
                .strip_prefix(&format!("tray-{session}-{connection}-"))
                .filter(|id| !id.is_empty())
                .ok_or("远端托盘图标或会话已变化。")?
                .to_owned();
            if !observed.enabled_tray_icons.contains(&raw_id) {
                return Err("该远端托盘图标尚未开启本机映射。".into());
            }
            let (in_desktop, prior_visible) = match &observed.last_source {
                Some(src) => {
                    let vis: std::collections::BTreeSet<u64> = src
                        .windows
                        .iter()
                        .filter(|w| w.role == WindowRole::Independent && w.visible && !w.minimized)
                        .map(|w| w.window_id)
                        .collect();
                    (src.mapped_display.is_some(), vis)
                }
                None => (false, Default::default()),
            };
            ((session, connection), raw_id, in_desktop, prior_visible)
        };

        self.mapping_step(session, None, |client, id| {
            client.desktop_action(
                id,
                session.1,
                anyremote_debug_client::DesktopAction::ActivateTrayIcon {
                    icon_id: raw_icon_id,
                    action,
                },
            )
        })
        .await?;

        if in_desktop {
            return Ok(None);
        }

        // In standalone APP mode, if activating the tray icon caused a tray
        // context menu (ContextClick) or a previously hidden/new independent
        // window to appear on the remote desktop, return its token so the
        // client maps and focuses it immediately.
        let want_context = matches!(action, anyremote_session::TrayIconAction::ContextClick);
        for _ in 0..25 {
            {
                let observed = self.observer.observed.lock().unwrap();
                if observed.connection == Some(session)
                    && observed.allowed
                    && let Some(src) = &observed.last_source
                    && let Some(win) = src
                        .windows
                        .iter()
                        .filter(|w| {
                            w.role == WindowRole::Independent
                                && w.visible
                                && !w.minimized
                                && (want_context || !w.transient_popup)
                                && !prior_visible.contains(&w.window_id)
                                && !src.attachments.iter().any(|a| {
                                    a.connection_id == session.1
                                        && a.target.window_id() == Some(w.window_id)
                                })
                        })
                        .max_by_key(|w| (want_context && w.transient_popup, w.foreground, w.window_id))
                {
                    return Ok(Some((
                        self.attempt().window(session.0, session.1, win.window_id),
                        win.transient_popup,
                    )));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        Ok(None)
    }

    /// Called by the endpoint's lifecycle queue, off the UI and observer threads.
    pub(crate) fn start(&self) {
        if self
            .observer
            .retired
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let events = self.observer.clone();
        let config = &self.observer.config;
        match EmbeddedClient::start_for_launcher(
            config.address,
            config.identity.clone(),
            config.software,
            move |event| events.event(event),
        ) {
            Ok(embedded) => {
                let mut runtime = self.runtime.lock().unwrap();
                let live = !runtime.shutdown;
                if live {
                    runtime.client = Some(embedded);
                }
                // Drop the mutex before joining a viewer retired during startup
                // or flushing initial tray watch restoration.
                drop(runtime);
                if live {
                    self.observer.flush_pending_tray_watch();
                }
            }
            Err(_) => {
                let reason = "Windows Remote 初始化失败，请检查客户端身份文件和图形设备后重试。";
                self.observer.disconnected(reason);
            }
        }
    }

    /// Invalidate all senders synchronously; the endpoint queue joins the viewer
    /// off-thread before opening a replacement (even after delete and re-add).
    pub(crate) fn retire(&self) -> Option<EmbeddedClient> {
        self.observer
            .retired
            .store(true, std::sync::atomic::Ordering::Release);
        let client = {
            let mut runtime = self.runtime.lock().unwrap();
            runtime.shutdown = true;
            runtime.client.take()
        };
        let mut observed = self.observer.observed.lock().unwrap();
        observed.file_drop.update(None);
        *observed = Observation::default();
        client
    }

    fn mapping_target(&self, id: &str, namespace: &str) -> Result<((u64, u64), u64), String> {
        let observed = self.observer.observed.lock().unwrap();
        let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
        let target = id
            .strip_prefix(&format!("{namespace}-{session}-{connection}-"))
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or("远端窗口或会话已变化。")?;
        Ok(((session, connection), target))
    }

    fn target_attachment(&self, connection: u64, target: Target) -> Option<u64> {
        self.observer
            .observed
            .lock()
            .unwrap()
            .attachments
            .iter()
            .find(|a| a.connection_id == connection && target.matches(a.target))
            .map(|a| a.id)
    }

    pub(crate) async fn open(&self, id: &str) -> Result<PresentedView, String> {
        let operation = self
            .mapping_operation
            .clone()
            .try_lock_owned()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, window) = self.mapping_target(id, "w")?;
        self.open_target(operation, session, Target::Window(window), None)
            .await
    }

    /// Caller serializes the attachment change with `mapping_operation`.
    async fn select_window_target(
        &self,
        session: (u64, u64),
        window: u64,
        grant: launch::Grant,
    ) -> Result<(), String> {
        let (in_desktop, already_open) = {
            let mut state = self.observer.observed.lock().unwrap();
            let targets = || {
                state
                    .attachments
                    .iter()
                    .filter(|a| a.connection_id == session.1)
            };
            let desktop = targets().any(|a| a.target.window_id().is_none());
            let existing = targets().any(|a| a.target.window_id() == Some(window));
            if !existing {
                state.presentation.creating(Target::Window(window));
            }
            (desktop, existing)
        };
        if in_desktop {
            self.observer
                .observed
                .lock()
                .unwrap()
                .desktop_saved_windows
                .retain(|&w| w != window);
            return self
                .mapping_step(session, Some(grant), |c, id| {
                    c.select(id, session.1, EmbeddedIntent::Open(window))
                })
                .await;
        }
        if !already_open {
            self.mapping_step(session, Some(grant), |c, id| {
                c.open_window_view(id, session.1, window)
            })
            .await?;
        }
        // `Command::SelectView` runs synchronous catalog observation on the host.
        // If another window on a busy remote desktop emits a WinEvent mid-scan,
        // retry `select_view` across the host's ~15ms observation recovery window
        // instead of tearing down an already-attached view.
        const SELECT_OBSERVATION_RETRIES: usize = 6;
        const SELECT_OBSERVATION_RETRY_DELAY: std::time::Duration =
            std::time::Duration::from_millis(40);

        for attempt in 0..=SELECT_OBSERVATION_RETRIES {
            let attachment = self
                .target_attachment(session.1, Target::Window(window))
                .ok_or("远端窗口映射已关闭。")?;
            match self
                .mapping_step(session, Some(grant), |c, id| {
                    c.select_view(id, session.1, attachment)
                })
                .await
            {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < SELECT_OBSERVATION_RETRIES
                        && error.contains("window changed during observation") =>
                {
                    tokio::time::sleep(SELECT_OBSERVATION_RETRY_DELAY).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded retry loop always returns")
    }

    pub(crate) async fn close(&self, id: &str) -> Result<(), String> {
        let _operation = self
            .mapping_operation
            .try_lock()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, window) = self.mapping_target(id, "w")?;
        let attachment = self
            .target_attachment(session.1, Target::Window(window))
            .ok_or("远端窗口映射已关闭。")?;
        self.mapping_step(session, None, |c, id| {
            c.close_view(id, session.1, attachment)
        })
        .await
    }

    pub(crate) async fn select_display(
        &self,
        id: &str,
        open: bool,
    ) -> Result<Option<PresentedView>, String> {
        let operation = self
            .mapping_operation
            .clone()
            .try_lock_owned()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, display) = self.mapping_target(id, "d")?;
        if open {
            return self
                .open_target(operation, session, Target::Display(display), None)
                .await
                .map(Some);
        }
        self.mapping_step(session, None, |c, id| {
            c.select(id, session.1, EmbeddedIntent::CloseDisplay(display))
        })
        .await?;
        Ok(None)
    }

    pub(crate) async fn restore_after_desktop_close(
        &self,
    ) -> Result<Option<PresentedView>, String> {
        let operation = self
            .mapping_operation
            .clone()
            .try_lock_owned()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let next = {
            let mut observed = self.observer.observed.lock().unwrap();
            let Some((session, connection)) = observed.connection.filter(|_| observed.allowed)
            else {
                observed.desktop_saved_windows.clear();
                return Ok(None);
            };
            let in_desktop = observed
                .attachments
                .iter()
                .any(|a| a.connection_id == connection && a.target.window_id().is_none());
            if in_desktop {
                return Ok(None);
            }
            let live_windows: std::collections::BTreeSet<u64> = observed
                .last_source
                .as_ref()
                .map(|src| {
                    src.windows
                        .iter()
                        .filter(|w| w.role == WindowRole::Independent && (w.visible || w.minimized))
                        .map(|w| w.window_id)
                        .collect()
                })
                .unwrap_or_default();
            observed
                .desktop_saved_windows
                .retain(|w| live_windows.contains(w));
            if observed.desktop_saved_windows.is_empty() {
                None
            } else {
                let primary = observed.desktop_saved_windows.remove(0);
                Some(((session, connection), primary))
            }
        };
        let Some((session, primary)) = next else {
            return Ok(None);
        };
        self.open_target(operation, session, Target::Window(primary), None)
            .await
            .map(Some)
    }

    pub(crate) async fn restore_parked_after_desktop(&self) {
        let Ok(_operation) = self.mapping_operation.try_lock() else {
            return;
        };
        let plan = {
            let mut observed = self.observer.observed.lock().unwrap();
            if observed.desktop_saved_windows.is_empty() {
                return;
            }
            let Some((session, connection)) = observed.connection.filter(|_| observed.allowed)
            else {
                observed.desktop_saved_windows.clear();
                return;
            };
            let in_desktop = observed
                .attachments
                .iter()
                .any(|a| a.connection_id == connection && a.target.window_id().is_none());
            if in_desktop {
                return;
            }
            let already_mapped: std::collections::BTreeSet<u64> = observed
                .attachments
                .iter()
                .filter(|a| a.connection_id == connection)
                .filter_map(|a| a.target.window_id())
                .collect();
            let live_windows: std::collections::BTreeSet<u64> = observed
                .last_source
                .as_ref()
                .map(|src| {
                    src.windows
                        .iter()
                        .filter(|w| w.role == WindowRole::Independent && (w.visible || w.minimized))
                        .map(|w| w.window_id)
                        .collect()
                })
                .unwrap_or_default();
            let remaining: Vec<u64> = std::mem::take(&mut observed.desktop_saved_windows)
                .into_iter()
                .filter(|w| live_windows.contains(w) && !already_mapped.contains(w))
                .collect();
            ((session, connection), observed.launch.grant, remaining)
        };
        let (session, grant, remaining) = plan;
        for window in remaining {
            let _ = self
                .mapping_step(session, Some(grant), |c, id| {
                    c.reopen_background_window_view(id, session.1, window)
                })
                .await;
        }
    }

    async fn select_display_target(
        &self,
        session: (u64, u64),
        display: u64,
        grant: launch::Grant,
    ) -> Result<(), String> {
        let parked: Vec<_> = {
            let mut observed = self.observer.observed.lock().unwrap();
            let mut selected_window = None;
            let mut other_windows = Vec::new();
            for a in observed
                .attachments
                .iter()
                .filter(|a| a.connection_id == session.1)
            {
                if let Some(win_id) = a.target.window_id() {
                    if Some(a.id) == observed.selected {
                        selected_window = Some(win_id);
                    } else {
                        other_windows.push(win_id);
                    }
                }
            }
            let mut saved_windows = Vec::new();
            if let Some(primary) = selected_window {
                saved_windows.push(primary);
            }
            for win_id in other_windows {
                if !saved_windows.contains(&win_id) {
                    saved_windows.push(win_id);
                }
            }
            if !saved_windows.is_empty() {
                observed.desktop_saved_windows = saved_windows;
            }
            observed
                .attachments
                .iter()
                .filter(|a| {
                    a.connection_id == session.1
                        && a.target.window_id().is_some()
                        && Some(a.id) != observed.selected
                })
                .map(|a| a.id)
                .collect()
        };
        for attachment in parked {
            self.mapping_step(session, Some(grant), |c, id| {
                c.close_view(id, session.1, attachment)
            })
            .await?;
        }
        self.observer
            .observed
            .lock()
            .unwrap()
            .presentation
            .creating(Target::Display(display));
        self.mapping_step(session, Some(grant), |c, id| {
            c.select(id, session.1, EmbeddedIntent::OpenDisplay(display))
        })
        .await
    }

    async fn mapping_step<E: std::fmt::Display>(
        &self,
        session: (u64, u64),
        grant: Option<launch::Grant>,
        request: impl FnOnce(&EmbeddedClient, u64) -> Result<(), E>,
    ) -> Result<(), String> {
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut observed = self.observer.observed.lock().unwrap();
            if observed.connection != Some(session)
                || grant.is_some_and(|g| !observed.allowed || g != observed.launch.grant)
            {
                return Err("远端会话或授权已变化。".into());
            }
            if observed.pending.is_some() {
                return Err("正在处理另一个窗口操作。".into());
            }
            observed.next_id = observed.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = observed.next_id;
            let (done, completed) = oneshot::channel();
            request(client, id).map_err(|error| error.to_string())?;
            observed.pending = Some(PendingMapping { id, grant, done });
            completed
        };
        completed
            .await
            .map_err(|_| "Windows Remote 已关闭。".to_string())?
    }
}

#[cfg(test)]
pub(crate) mod tests;
