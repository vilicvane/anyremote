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
        }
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
                exchange: None,
                microphone: None,
            }],
            ..Directory::empty_remote()
        }
    }

    pub(crate) fn initial_directory(&self) -> Directory {
        self.directory("connecting", "正在连接 Windows Remote…")
    }

    fn project(&self, attempt: Attempt, source: &EmbeddedDirectory) -> Directory {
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
            .filter(|info| info.role == WindowRole::Independent && (info.visible || info.minimized))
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
            if source.remote_allowed
                && source.attachments.iter().any(|a| {
                    a.connection_id == connection && a.target.window_id() == Some(info.window_id)
                })
            {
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
    exchange_attachment: Option<u64>,
    transfer: Option<exchange::Transfer>,
    file_drop: file_drop::State,
    microphone: microphone::Observation,
    launch: launch::Observation,
    presentation: presentation::Observation,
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
}

impl Observer {
    fn presentation(
        &self,
        session: u64,
        connection: u64,
        attachment: u64,
        frame: presentation::Frame,
    ) {
        let mut observed = self.observed.lock().unwrap();
        if observed.allowed && observed.connection == Some((session, connection)) {
            let admitted = observed.attachments.iter().any(|a| {
                a.connection_id == connection
                    && a.id == attachment
                    && frame.target.matches(a.target)
            });
            observed.presentation.event(attachment, frame, admitted);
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
            observed.exchange_attachment = None;
            observed.file_drop.update(None);
            observed.transfer = None;
            observed.microphone.clear();
            observed.launch.clear();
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
                let Observation { reads, launch, .. } = &mut *observed;
                reads.retain(|_, read| {
                    source.remote_allowed
                        && match &read.target {
                            AssetTarget::Window(window, _) => source.windows.iter().any(|w| {
                                w.window_id == *window
                                    && w.role == WindowRole::Independent
                                    && (w.visible || w.minimized)
                            }),
                            AssetTarget::LauncherIcon(launcher) => {
                                source.launcher_icons
                                    && (source.launchers.iter().any(|l| l.id == *launcher)
                                        || launch.accepts_launcher_id(launcher))
                            }
                        }
                });
                drop(observed);
                if drop_changed {
                    file_drop::refresh(drop_key);
                }
                (self.publish)(self.config.project(self.attempt, &source));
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
                    observed.launch.launched(id, app.app_id);
                }
            }
            EmbeddedEvent::AppExited {
                connection_id,
                app_id,
                exit_code,
            } => {
                let mut observed = self.observed.lock().unwrap();
                if observed.allowed && observed.connection.is_some_and(|(_, c)| c == connection_id)
                {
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
                if let Some((session, connection)) = connection
                    && let Err(error) = crate::shell::identify_remote_viewer(
                        hwnd,
                        &self.config.backend_id,
                        &app_id(session, application),
                        Some(&self.attempt.window(session, connection, window_id)),
                    )
                {
                    diagnostic!("Cannot group remote viewer: {error}");
                }
            }
            EmbeddedEvent::PresentingDisplay { hwnd, .. } => {
                file_drop::bind(hwnd, None, self);
                if let Err(error) = crate::shell::identify_remote_viewer(
                    hwnd,
                    &self.config.backend_id,
                    "desktop",
                    None,
                ) {
                    diagnostic!("Cannot group remote desktop: {error}");
                }
            }
            EmbeddedEvent::Disconnected(reason) => {
                self.disconnected(&format!("Windows Remote 连接已断开：{reason}"))
            }
            EmbeddedEvent::Stopped(error) => {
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
        let observer = Arc::new(Observer {
            config,
            attempt,
            retired: Default::default(),
            runtime: Arc::downgrade(&runtime),
            observed: Mutex::new(Observation::default()),
            publish: Box::new(publish),
            invalidate: Box::new(invalidate),
        });
        Self {
            observer,
            runtime,
            mapping_operation: Arc::default(),
            thumbnail_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            metadata_slots: Arc::new(tokio::sync::Semaphore::new(5)),
        }
    }

    pub(crate) fn attempt(&self) -> Attempt {
        self.observer.attempt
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
                if !runtime.shutdown {
                    runtime.client = Some(embedded);
                }
                // Drop the mutex before joining a viewer retired during startup.
                drop(runtime);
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

    async fn select_display_target(
        &self,
        session: (u64, u64),
        display: u64,
        grant: launch::Grant,
    ) -> Result<(), String> {
        let parked: Vec<_> = {
            let observed = self.observer.observed.lock().unwrap();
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
