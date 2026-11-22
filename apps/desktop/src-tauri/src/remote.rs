//! Projects authenticated Windows host state into the launcher's directory.
//! The native session owns the connection, video surface, input and attachment.
use crate::model::{Application, Backend, Capabilities, Directory, Mapping, RemoteWindow};
use anyremote_debug_client::{EmbeddedClient, EmbeddedDirectory, EmbeddedEvent, EmbeddedIntent};
use anyremote_session::WindowRole;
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
            self.directory("restricted", "等待 Windows 会话允许远程访问。")
        };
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
            if source.mapped_window == Some(info.window_id) {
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
    next_id: u64,
    pending: Option<(u64, Completion)>,
}

struct Observer {
    config: RemoteConfig,
    observed: Mutex<Observation>,
    publish: Box<dyn Fn(Directory) + Send + Sync>,
}

impl Observer {
    fn disconnected(&self, reason: &str) {
        {
            let mut observed = self.observed.lock().unwrap();
            observed.connection = None;
            observed.allowed = false;
            if let Some((_, done)) = observed.pending.take() {
                let _ = done.send(Err(reason.into()));
            }
            if observed.offline {
                return;
            }
            observed.offline = true;
        }
        (self.publish)(self.config.directory("offline", reason));
    }

    fn event(&self, event: EmbeddedEvent) {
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
                drop(observed);
                (self.publish)(self.config.project(&source));
            }
            EmbeddedEvent::Reply { id, result } => {
                let mut observed = self.observed.lock().unwrap();
                if let Some((_, done)) = observed.pending.take_if(|(pending, _)| *pending == id) {
                    let _ = done.send(result);
                }
            }
            EmbeddedEvent::Presenting {
                app_id: application,
                hwnd,
            } => {
                let connection = self.observed.lock().unwrap().connection;
                if let Some((session, _)) = connection
                    && let Err(error) = crate::shell::identify_remote_viewer(
                        hwnd,
                        &self.config.backend_id,
                        &app_id(session, application),
                    )
                {
                    diagnostic!("Cannot group remote viewer: {error}");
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
    ) -> Self {
        let observer = Arc::new(Observer {
            config,
            observed: Mutex::new(Observation::default()),
            publish: Box::new(publish),
        });
        Self {
            observer,
            runtime: Arc::new(Mutex::default()),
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

    pub(crate) async fn open(&self, id: &str) -> Result<(), String> {
        self.select(id, true).await
    }

    pub(crate) async fn close(&self, id: &str) -> Result<(), String> {
        self.select(id, false).await
    }

    async fn select(&self, window_id: &str, open: bool) -> Result<(), String> {
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut observed = self.observer.observed.lock().unwrap();
            let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
            let window = window_id
                .strip_prefix(&format!("w-{session}-{connection}-"))
                .and_then(|id| id.parse::<u64>().ok())
                .ok_or("远端窗口或会话已变化。")?;
            if open && !observed.allowed {
                return Err("Windows 会话当前不允许远程访问。".into());
            }
            if observed.pending.is_some() {
                return Err("正在处理另一个窗口操作。".into());
            }
            observed.next_id = observed.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = observed.next_id;
            let (done, completed) = oneshot::channel();
            let intent = if open {
                EmbeddedIntent::Open(window)
            } else {
                EmbeddedIntent::Close(window)
            };
            client
                .select(id, connection, intent)
                .map_err(|error| error.to_string())?;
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
            session_id: Some(11),
            connection_id: Some(21),
            connected: true,
            remote_allowed: true,
            apps: vec![],
            windows: vec![window, owned],
            mapped_window: Some(u64::MAX),
        };
        let result = config.project(&source);
        assert_eq!(result.windows.len(), 1);
        assert_eq!(result.applications.len(), 1);
        assert_eq!(result.applications[0].name, "Windows 进程 42");
        assert_eq!(result.windows[0].id, "w-11-21-18446744073709551615");
        assert_eq!(result.mappings[0].window_id, result.windows[0].id);
        source.connection_id = Some(22);
        assert_ne!(config.project(&source).windows[0].id, result.windows[0].id);
    }
}
