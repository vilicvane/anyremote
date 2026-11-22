//! Projects authenticated Windows host state into the launcher's directory.
//! The native session owns the connection, video surface, input and attachment.
pub(crate) mod assets;
mod commands;
pub(crate) mod exchange;
mod file_drop;
mod microphone;
use crate::model::{
    Application, Backend, Capabilities, Directory, Mapping, RemoteDisplay, RemoteWindow,
};
use anyremote_debug_client::{EmbeddedClient, EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent};
use anyremote_session::{Attachment, WindowAssetKind, WindowRole};
use assets::AssetReads;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

#[derive(Clone)]
pub(crate) struct RemoteConfig {
    address: SocketAddr,
    identity: PathBuf,
    software: bool,
    backend_id: String,
}

impl RemoteConfig {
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
        }))
    }

    fn directory(&self, status: &str, description: &str) -> Directory {
        Directory {
            revision: 0, // Assigned by Host when publishing.
            mode: "remote".into(),
            backends: vec![Backend {
                id: self.backend_id.clone(),
                name: "Windows Remote".into(),
                hostname: self.address.to_string(),
                description: description.into(),
                status: status.into(),
                latency_ms: None,
            }],
            applications: Vec::new(),
            windows: Vec::new(),
            displays: Vec::new(),
            commands: Default::default(),
            exchange: None,
            microphone: None,
            mappings: Vec::new(),
            media_sessions: Vec::new(),
        }
    }

    pub(crate) fn initial_directory(&self) -> Directory {
        self.directory("connecting", "正在连接 Windows Remote…")
    }

    fn project(&self, source: &EmbeddedDirectory) -> Directory {
        let (Some(session), Some(connection)) = (source.session_id, source.connection_id) else {
            return self.initial_directory();
        };
        let mut directory = if source.remote_allowed {
            self.directory("online", "")
        } else {
            self.directory("restricted", commands::session_status(source))
        };
        directory.commands = commands::project(source, session, connection);
        let mut apps = BTreeMap::new();
        for info in source
            .windows
            .iter()
            .filter(|info| info.role == WindowRole::Independent && (info.visible || info.minimized))
        {
            let app = apps.entry(info.app_id).or_insert_with(|| {
                let name = source
                    .apps
                    .iter()
                    .find(|app| app.app_id == info.app_id && !app.label.is_empty())
                    .map_or_else(
                        || format!("Windows 进程 {}", info.process_id),
                        |app| app.label.clone(),
                    );
                Application {
                    id: app_id(session, info.app_id),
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
            let id = format!("w-{session}-{connection}-{}", info.window_id);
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
            directory.exchange = target_id.map(|target_id| crate::model::ExchangeTarget {
                target_id,
                token: format!("x-{session}-{connection}-{attachment}"),
            });
        }
        directory.microphone = microphone::target(source, session, connection);
        directory.displays = source
            .displays
            .iter()
            .map(|display| RemoteDisplay {
                id: format!("d-{session}-{connection}-{}", display.display_id),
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

#[derive(Default)]
struct Observation {
    connection: Option<(u64, u64)>,
    allowed: bool,
    offline: bool,
    attachments: Vec<Attachment>,
    selected: Option<u64>,
    next_id: u64,
    pending: Option<(u64, Completion)>,
    reads: AssetReads,
    exchange_attachment: Option<u64>,
    transfer: Option<exchange::Transfer>,
    file_drop: file_drop::State,
    microphone: microphone::Observation,
}

struct Observer {
    config: RemoteConfig,
    runtime: std::sync::Weak<Mutex<Runtime>>,
    observed: Mutex<Observation>,
    publish: Box<dyn Fn(Directory) + Send + Sync>,
    invalidate: Box<dyn Fn(String, WindowAssetKind) + Send + Sync>,
}

impl Observer {
    fn disconnected(&self, reason: &str) {
        {
            let mut observed = self.observed.lock().unwrap();
            observed.connection = None;
            observed.attachments.clear();
            observed.selected = None;
            observed.allowed = false;
            observed.exchange_attachment = None;
            observed.file_drop.update(None);
            observed.transfer = None;
            observed.microphone.clear();
            observed.reads.clear();
            if let Some((_, done)) = observed.pending.take() {
                let _ = done.send(Err(reason.into()));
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
        match event {
            EmbeddedEvent::Directory(source) => {
                let mut observed = self.observed.lock().unwrap();
                if observed.offline && !source.connected {
                    return;
                }
                observed.offline = false;
                observed.connection = source
                    .session_id
                    .zip(source.connection_id)
                    .filter(|_| source.connected);
                observed.allowed = source.remote_allowed;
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
                observed.reads.retain(|_, read| {
                    source.remote_allowed
                        && source.windows.iter().any(|w| {
                            w.window_id == read.window
                                && w.role == WindowRole::Independent
                                && (w.visible || w.minimized)
                        })
                });
                drop(observed);
                if drop_changed {
                    file_drop::refresh(drop_key);
                }
                (self.publish)(self.config.project(&source));
            }
            EmbeddedEvent::Reply { id, result } => {
                let mut observed = self.observed.lock().unwrap();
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
                } else if let Some((_, done)) =
                    observed.pending.take_if(|(pending, _)| *pending == id)
                {
                    let _ = done.send(result);
                }
            }
            EmbeddedEvent::WindowAsset {
                id,
                connection_id,
                window_id,
                asset,
            } => {
                let (current, read) = {
                    let mut observed = self.observed.lock().unwrap();
                    (
                        observed
                            .connection
                            .filter(|(_, c)| observed.allowed && *c == connection_id),
                        observed.reads.remove(&id),
                    )
                };
                if let Some(read) = read {
                    let result = if let Some((session, _)) = current
                        && read.window == window_id
                        && read.kind == asset.kind()
                    {
                        crate::shell::apply_remote_viewer_asset(
                            &format!("w-{session}-{connection_id}-{window_id}"),
                            &asset,
                        );
                        Ok(Arc::new(asset))
                    } else {
                        Err("远端窗口已变化。".into())
                    };
                    let _ = read.done.send(Some(result));
                }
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
                    crate::shell::request_remote_attention(&format!(
                        "w-{session}-{connection}-{window_id}"
                    ));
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
                            .retain(|_, read| !(read.window == window_id && read.kind == kind));
                    }
                    connection
                };
                if let Some((session, current)) = connection {
                    (self.invalidate)(format!("w-{session}-{current}-{window_id}"), kind);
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
                        Some(&format!("w-{session}-{connection}-{window_id}")),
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
        publish: impl Fn(Directory) + Send + Sync + 'static,
        invalidate: impl Fn(String, WindowAssetKind) + Send + Sync + 'static,
    ) -> Self {
        let runtime = Arc::new(Mutex::default());
        let observer = Arc::new(Observer {
            config,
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

    pub(crate) fn start(&self) {
        // Identity loading and graphics initialization can block. Keep them off
        // the launcher thread so it can paint the initial connection state.
        let session = self.clone();
        tauri::async_runtime::spawn_blocking(move || session.connect(false));
    }

    fn connect(&self, retry: bool) -> Result<(), String> {
        let mut runtime = self.runtime.lock().unwrap();
        if runtime.shutdown {
            return Err("客户端已退出。".into());
        }
        if retry && !self.observer.observed.lock().unwrap().offline {
            return Ok(());
        }
        // Drop joins the previous window/network owner before another may publish.
        drop(runtime.client.take());
        self.observer.observed.lock().unwrap().offline = false;
        (self.observer.publish)(self.observer.config.initial_directory());
        let events = self.observer.clone();
        let config = &self.observer.config;
        match EmbeddedClient::start(
            config.address,
            config.identity.clone(),
            config.software,
            move |event| events.event(event),
        ) {
            Ok(embedded) => {
                runtime.client = Some(embedded);
                Ok(())
            }
            Err(_) => {
                let reason = "Windows Remote 初始化失败，请检查客户端身份文件和图形设备后重试。";
                self.observer.disconnected(reason);
                Err(reason.into())
            }
        }
    }

    pub(crate) async fn reconnect(&self) -> Result<(), String> {
        let session = self.clone();
        tauri::async_runtime::spawn_blocking(move || session.connect(true))
            .await
            .map_err(|error| error.to_string())?
    }

    pub(crate) fn shutdown(&self) {
        let mut runtime = self.runtime.lock().unwrap();
        runtime.shutdown = true;
        drop(runtime.client.take());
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

    fn window_attachment(&self, connection: u64, window: u64) -> Option<u64> {
        self.observer
            .observed
            .lock()
            .unwrap()
            .attachments
            .iter()
            .find(|a| a.connection_id == connection && a.target.window_id() == Some(window))
            .map(|a| a.id)
    }

    pub(crate) async fn open(&self, id: &str) -> Result<(), String> {
        let _operation = self
            .mapping_operation
            .try_lock()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, window) = self.mapping_target(id, "w")?;
        let in_desktop = self
            .observer
            .observed
            .lock()
            .unwrap()
            .attachments
            .iter()
            .any(|a| a.connection_id == session.1 && a.target.window_id().is_none());
        if in_desktop {
            return self
                .mapping_step(session, |c, id| {
                    c.select(id, session.1, EmbeddedIntent::Open(window))
                })
                .await;
        }
        if self.window_attachment(session.1, window).is_none() {
            self.mapping_step(session, |c, id| c.open_window_view(id, session.1, window))
                .await?;
        }
        let attachment = self
            .window_attachment(session.1, window)
            .ok_or("远端窗口映射已关闭。")?;
        self.mapping_step(session, |c, id| c.select_view(id, session.1, attachment))
            .await
    }

    pub(crate) async fn close(&self, id: &str) -> Result<(), String> {
        let _operation = self
            .mapping_operation
            .try_lock()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, window) = self.mapping_target(id, "w")?;
        let attachment = self
            .window_attachment(session.1, window)
            .ok_or("远端窗口映射已关闭。")?;
        self.mapping_step(session, |c, id| c.close_view(id, session.1, attachment))
            .await
    }

    pub(crate) async fn select_display(&self, id: &str, open: bool) -> Result<(), String> {
        let _operation = self
            .mapping_operation
            .try_lock()
            .map_err(|_| "正在处理另一个窗口操作。")?;
        let (session, display) = self.mapping_target(id, "d")?;
        if open {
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
                self.mapping_step(session, |c, id| c.close_view(id, session.1, attachment))
                    .await?;
            }
        }
        let intent = if open {
            EmbeddedIntent::OpenDisplay(display)
        } else {
            EmbeddedIntent::CloseDisplay(display)
        };
        self.mapping_step(session, |c, id| c.select(id, session.1, intent))
            .await
    }

    async fn mapping_step<E: std::fmt::Display>(
        &self,
        session: (u64, u64),
        request: impl FnOnce(&EmbeddedClient, u64) -> Result<(), E>,
    ) -> Result<(), String> {
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut observed = self.observer.observed.lock().unwrap();
            if observed.connection != Some(session) {
                return Err("远端会话或授权已变化。".into());
            }
            if observed.pending.is_some() {
                return Err("正在处理另一个窗口操作。".into());
            }
            observed.next_id = observed.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = observed.next_id;
            let (done, completed) = oneshot::channel();
            request(client, id).map_err(|error| error.to_string())?;
            observed.pending = Some((id, done));
            completed
        };
        completed
            .await
            .map_err(|_| "Windows Remote 已关闭。".to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{Geometry, WindowInfo};

    #[test]
    fn projected_ids_keep_host_precision_and_only_independent_windows_are_candidates() {
        let config = RemoteConfig {
            address: "127.0.0.1:47990".parse().unwrap(),
            identity: PathBuf::new(),
            software: true,
            backend_id: "windows".into(),
        };
        let window = WindowInfo {
            window_id: u64::MAX,
            app_id: u64::MAX - 1,
            role: WindowRole::Independent,
            parent_window_id: None,
            title: "Workspace".into(),
            process_id: 42,
            dpi: 96,
            monitor_dpi: 144,
            frame: None,
            mode: None,
            geometry: Geometry {
                position_revision: 1,
                layout_revision: 1,
                input_revision: 1,
                window: [0, 0, 100, 100],
                client: [1, 10, 99, 99],
                capture_origin: [0, 0],
            },
            visible: true,
            enabled: true,
            minimized: false,
            foreground: false,
        };
        let owned = WindowInfo {
            window_id: 9,
            role: WindowRole::Owned,
            parent_window_id: Some(window.window_id),
            ..window.clone()
        };
        let mut source = EmbeddedDirectory {
            desktop_ready_revision: Some(1),
            input_desktop: Some((1, anyremote_session::InputDesktopState::DefaultActive)),
            launchers: Vec::new(),
            windows_session: None,
            attachments: vec![Attachment {
                id: 7,
                connection_id: 21,
                target: anyremote_session::ViewTarget::Window {
                    app_id: window.app_id,
                    window_id: window.window_id,
                },
            }],
            selected_attachment: Some(7),
            session_id: Some(11),
            connection_id: Some(21),
            connected: true,
            remote_allowed: true,
            apps: vec![],
            windows: vec![window, owned],
            displays: vec![anyremote_session::DisplayInfo {
                display_id: u64::MAX,
                name: "Test display".into(),
                revision: 1,
                bounds: [-1280, 0, 0, 720],
                dpi: 144,
                primary: false,
            }],
            mapped_display: None,
            exchange_attachment: None,
            microphone_attachment: None,
            microphone_enabled: false,
            mapped_window: Some(u64::MAX),
        };
        let result = config.project(&source);
        assert_eq!(result.windows.len(), 1);
        assert_eq!(result.displays[0].id, "d-11-21-18446744073709551615");
        assert_eq!(result.displays[0].width, 1280);
        assert_eq!(result.applications.len(), 1);
        assert_eq!(result.applications[0].name, "Windows 进程 42");
        assert_eq!(result.windows[0].id, "w-11-21-18446744073709551615");
        assert_eq!(result.mappings[0].window_id, result.windows[0].id);
        assert!(result.microphone.is_none());
        source.microphone_attachment = Some(7);
        source.microphone_enabled = true;
        let projected = config
            .project(&source)
            .microphone
            .expect("selected microphone");
        assert_eq!(projected.token, "m-11-21-7");
        assert_eq!(projected.target_id, result.windows[0].id);
        assert!(projected.enabled);
        source.selected_attachment = None;
        assert!(config.project(&source).microphone.is_none());
        source.connection_id = Some(22);
        assert_ne!(config.project(&source).windows[0].id, result.windows[0].id);
    }
}
