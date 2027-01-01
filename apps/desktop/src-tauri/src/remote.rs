//! Projects authenticated Windows host state into the launcher's directory.
//! The native session owns the connection, video surface, input and attachment.
mod activation;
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
    pub(crate) appearance: crate::profiles::RemoteAppearance,
    pub(crate) mapped_tray_icons: Vec<String>,
    pub(crate) ignored_auto_map_apps: Vec<String>,
    pub(crate) allow_audio: bool,
    pub(crate) allow_microphone: bool,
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
            appearance: Default::default(),
            mapped_tray_icons: Vec::new(),
            ignored_auto_map_apps: Vec::new(),
            allow_audio: true,
            allow_microphone: true,
        }
    }

    pub(crate) fn with_appearance(mut self, appearance: crate::profiles::RemoteAppearance) -> Self {
        self.appearance = appearance;
        self
    }

    pub(crate) fn with_mapped_tray_icons(mut self, mapped_tray_icons: Vec<String>) -> Self {
        self.mapped_tray_icons = mapped_tray_icons;
        self
    }

    pub(crate) fn with_ignored_auto_map_apps(mut self, ignored_auto_map_apps: Vec<String>) -> Self {
        self.ignored_auto_map_apps = ignored_auto_map_apps;
        self
    }

    pub(crate) fn with_allow_audio(mut self, allow_audio: bool) -> Self {
        self.allow_audio = allow_audio;
        self
    }

    pub(crate) fn with_allow_microphone(mut self, allow_microphone: bool) -> Self {
        self.allow_microphone = allow_microphone;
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
            appearance: Default::default(),
            mapped_tray_icons: Vec::new(),
            ignored_auto_map_apps: Vec::new(),
            allow_audio: true,
            allow_microphone: true,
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
                appearance: self.appearance.to_view(),
                commands: Default::default(),
                tray_state: Default::default(),
                exchange: None,
                microphone: None,
                session_audio: None,
                session_microphone: None,
                compatibility: None,
            }],
            ..Directory::empty_remote()
        }
    }

    pub(crate) fn initial_directory(&self) -> Directory {
        self.directory("connecting", "正在连接 Windows Remote…")
    }

    #[cfg(test)]
    fn project(&self, attempt: Attempt, source: &EmbeddedDirectory) -> Directory {
        let ignored: std::collections::BTreeSet<String> =
            self.ignored_auto_map_apps.iter().cloned().collect();
        self.project_state(
            attempt,
            source,
            &std::collections::BTreeSet::new(),
            &ignored,
            None,
            &[],
            self.allow_audio,
            self.allow_microphone,
        )
    }

    #[cfg(test)]
    fn project_with_tray(
        &self,
        attempt: Attempt,
        source: &EmbeddedDirectory,
        enabled_tray_icons: &std::collections::BTreeSet<String>,
    ) -> Directory {
        let ignored: std::collections::BTreeSet<String> =
            self.ignored_auto_map_apps.iter().cloned().collect();
        self.project_state(
            attempt,
            source,
            enabled_tray_icons,
            &ignored,
            None,
            &[],
            self.allow_audio,
            self.allow_microphone,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn project_state(
        &self,
        attempt: Attempt,
        source: &EmbeddedDirectory,
        enabled_tray_icons: &std::collections::BTreeSet<String>,
        ignored_auto_map_apps: &std::collections::BTreeSet<String>,
        presented_attachments: Option<&std::collections::BTreeSet<u64>>,
        desktop_saved_windows: &[SavedDesktopWindow],
        session_audio_allowed: bool,
        session_mic_allowed: bool,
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
        for info in source.windows.iter().filter(|info| {
            info.role == WindowRole::Independent
                && !info.transient_popup
                && !info.floating_overlay
                && (info.visible || info.minimized)
        }) {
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
            let aspect_size = window_aspect_size(info.minimized, info.mode, info.geometry.window);
            let auto_map_ignored = anyremote_debug_client::auto_map_app_key(info)
                .map(|key| ignored_auto_map_apps.contains(&key));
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
                auto_map_ignored,
                thumbnail: None,
                progress: None,
                aspect_size,
            });
        }
        if source.remote_allowed {
            directory.desktop_retained_windows = desktop_saved_windows
                .iter()
                .map(|saved| attempt.window(session, connection, saved.window_id))
                .collect();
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
        directory.backends[0].session_audio =
            source
                .audio_session_supported
                .then_some(crate::model::SessionAudioView {
                    supported: true,
                    allowed: session_audio_allowed,
                });
        directory.backends[0].session_microphone =
            source
                .microphone_session_supported
                .then(|| crate::model::SessionMicrophoneView {
                    supported: true,
                    allowed: session_mic_allowed,
                    demanded: source.microphone_demanded,
                    capturing: session_mic_allowed && source.microphone_capturing,
                    error: if session_mic_allowed {
                        source.microphone_error.clone()
                    } else {
                        None
                    },
                });
        directory.backends[0].compatibility = Some(evaluate_host_compatibility(
            source.host_version.as_deref(),
            env!("CARGO_PKG_VERSION"),
            source.host_build.as_deref(),
            source
                .host_protocol_version
                .unwrap_or(anyremote_session::PROTOCOL_VERSION),
        ));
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
                            icon_frame_key: icon.icon_frame_key,
                            icon_blank: icon.icon_blank,
                        })
                        .collect();
                }
            }
        }
        directory
    }
}

fn parse_semver_triplet(raw: &str) -> Option<(u64, u64, u64)> {
    let core = raw.trim().split(['-', '+']).next()?.trim();
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

pub(crate) fn evaluate_host_compatibility(
    host_version: Option<&str>,
    client_version: &str,
    host_build: Option<&str>,
    protocol_version: u32,
) -> crate::model::BackendCompatibility {
    let state = match (
        host_version.and_then(parse_semver_triplet),
        parse_semver_triplet(client_version),
    ) {
        (None, _) => "hostOlder",
        (Some(host), Some(client)) if host < client => "hostOlder",
        (Some(host), Some(client)) if host > client => "clientOlder",
        _ => "compatible",
    };
    crate::model::BackendCompatibility {
        state: state.to_owned(),
        host_version: host_version.map(str::to_owned),
        client_version: client_version.to_owned(),
        host_build: host_build.map(str::to_owned),
        protocol_version,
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

/// Snapshot of a mapped ordinary remote window captured before an unexpected
/// disconnect. Auto-remap on reconnect strictly matches the same live remote
/// process instance `(process_id, process_start_time)` so restarted apps are
/// never force-mapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReconnectWindowSnapshot {
    pub process_id: u32,
    pub process_start_time: u64,
    pub app_group_id: Option<String>,
    pub title: String,
    pub topology: String,
    pub placement: Option<anyremote_debug_client::MappedWindowPlacement>,
    pub is_primary: bool,
}

#[derive(Clone, Debug)]
struct SavedDesktopWindow {
    window_id: u64,
    topology: String,
    client_placement: Option<anyremote_debug_client::MappedWindowPlacement>,
}

type TrayActivationResult = (Option<[i32; 2]>, Option<u64>);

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
    session_audio_allowed: bool,
    session_mic_allowed: bool,
    session_mic_device_id: Option<String>,
    launch: launch::Observation,
    presentation: presentation::Observation,
    /// User's persisted opt-in set of remote tray icon IDs; preserved across
    /// disconnects, reconnects, and temporary remote app restarts.
    desired_tray_icons: std::collections::BTreeSet<String>,
    /// User's persisted auto-map blacklist of stable application keys; preserved
    /// across disconnects and reconnects.
    ignored_auto_map_apps: std::collections::BTreeSet<String>,
    /// Currently active subset (`desired_tray_icons ∩ live source.tray_icons`),
    /// cleared immediately when offline or restricted (Record 98).
    enabled_tray_icons: std::collections::BTreeSet<String>,
    /// Last `SetTrayIconWatch` list transmitted on the current connection.
    synced_tray_watch: Option<Vec<String>>,
    desktop_transition_active: bool,
    desktop_saved_windows: Vec<SavedDesktopWindow>,
    active_topology: String,
    last_session_id: Option<u64>,
    live_positions: std::collections::HashMap<u64, anyremote_debug_client::MappedWindowPlacement>,
    window_slots: std::collections::HashMap<u64, (String, usize)>,
    last_mapped_snapshots: Vec<ReconnectWindowSnapshot>,
    last_source: Option<EmbeddedDirectory>,
    recent_tray_context: Option<activation::TrackedTrayPopup>,
    tracked_tray_popup: Option<activation::TrackedTrayPopup>,
    followup_intent: Option<activation::ActivationIntent>,
    notification_requests: BTreeMap<u64, oneshot::Sender<Result<Option<u64>, String>>>,
    tray_requests: BTreeMap<u64, oneshot::Sender<Result<TrayActivationResult, String>>>,
    close_requests: BTreeMap<u64, oneshot::Sender<Result<(), String>>>,
    media_controls: BTreeMap<u64, anyremote_session::WindowMediaControls>,
}

struct Observer {
    config: RemoteConfig,
    attempt: Attempt,
    layout_store: Option<Arc<crate::window_layout_store::WindowLayoutStore>>,
    retired: std::sync::atomic::AtomicBool,
    runtime: std::sync::Weak<Mutex<Runtime>>,
    observed: Mutex<Observation>,
    publish: Box<dyn Fn(Directory) + Send + Sync>,
    invalidate: Box<dyn Fn(String, WindowAssetKind) + Send + Sync>,
    attention: Box<dyn Fn(String) + Send + Sync>,
}

impl Observation {
    fn accepts_launcher(&self, id: &str) -> bool {
        self.launchers.contains(id) || self.launch.accepts_launcher_id(id)
    }

    fn accepts_launcher_icon(&self, id: &str) -> bool {
        self.launchers.contains(id) || self.launch.accepts_launcher_icon_id(id)
    }

    fn occupied_slots_for_group(
        &self,
        group: &str,
        exclude_window_id: Option<u64>,
    ) -> std::collections::BTreeSet<usize> {
        let active_windows: std::collections::BTreeSet<u64> = self
            .attachments
            .iter()
            .filter_map(|a| a.target.window_id())
            .collect();
        self.window_slots
            .iter()
            .filter(|(wid, (g, _))| {
                g == group && active_windows.contains(wid) && Some(**wid) != exclude_window_id
            })
            .map(|(_, (_, idx))| *idx)
            .collect()
    }

    fn refresh_mapped_snapshots(&mut self, source: &EmbeddedDirectory) {
        let Some((_, conn)) = self.connection else {
            return;
        };
        let mut snapshots = Vec::new();
        for att in self.attachments.iter().filter(|a| a.connection_id == conn) {
            let Some(win_id) = att.target.window_id() else {
                continue;
            };
            let Some(win) = source.windows.iter().find(|w| w.window_id == win_id) else {
                continue;
            };
            if win.role != WindowRole::Independent || win.transient_popup || win.floating_overlay {
                continue;
            }
            snapshots.push(ReconnectWindowSnapshot {
                process_id: win.process_id,
                process_start_time: win.process_start_time.unwrap_or(0),
                app_group_id: win.app_group_id.clone(),
                title: win.title.clone(),
                topology: self.active_topology.clone(),
                placement: self.live_positions.get(&win_id).copied(),
                is_primary: Some(att.id) == self.selected,
            });
        }
        // Put the selected/primary window first so restoration preserves ordering.
        snapshots.sort_by_key(|s| !s.is_primary);
        self.last_mapped_snapshots = snapshots;
    }

    fn refresh_desktop_saved_snapshots(&mut self, source: &EmbeddedDirectory) {
        let mut snapshots = Vec::new();
        for (idx, saved) in self.desktop_saved_windows.iter().enumerate() {
            let Some(win) = source
                .windows
                .iter()
                .find(|w| w.window_id == saved.window_id)
            else {
                continue;
            };
            if win.role != WindowRole::Independent || win.transient_popup || win.floating_overlay {
                continue;
            }
            snapshots.push(ReconnectWindowSnapshot {
                process_id: win.process_id,
                process_start_time: win.process_start_time.unwrap_or(0),
                app_group_id: win.app_group_id.clone(),
                title: win.title.clone(),
                topology: self.active_topology.clone(),
                placement: self
                    .live_positions
                    .get(&saved.window_id)
                    .copied()
                    .or(saved.client_placement),
                is_primary: idx == 0,
            });
        }
        self.last_mapped_snapshots = snapshots;
    }
}

/// True when an independent remote window is eligible for per-app persisted
/// layout slot restoration and recording. Fixed-size or non-maximizable
/// dialogs (e.g. login/auth windows, splash prompts, compact tools) share the
/// same `app_group_id` as their main app window and must neither inherit nor
/// overwrite the main window's saved bounds.
fn is_layout_slot_window(window: &anyremote_session::WindowInfo) -> bool {
    window.role == WindowRole::Independent
        && !window.transient_popup
        && !window.floating_overlay
        && window.frame.is_none_or(|f| f.can_resize && f.can_maximize)
}

impl Observer {
    pub(super) fn desktop_monitor_hint(&self) -> Option<[i32; 4]> {
        let store = self.layout_store.as_ref()?;
        let topo = crate::window_layout_store::current_topology_key();
        store.desktop_monitor(&self.config.backend_id, &topo)
    }

    fn resolve_placement_hint(
        &self,
        observed: &mut Observation,
        window_id: u64,
        explicit: Option<anyremote_debug_client::MappedWindowPlacement>,
        preserve_minimized: bool,
    ) -> Option<anyremote_debug_client::MappedWindowPlacement> {
        let window = observed
            .last_source
            .as_ref()?
            .windows
            .iter()
            .find(|w| w.window_id == window_id)?;
        if window.role != WindowRole::Independent
            || window.transient_popup
            || window.floating_overlay
        {
            return None;
        }
        let slot_eligible = is_layout_slot_window(window);
        let app_group_id = window.app_group_id.clone();

        if let Some(mut placement) = explicit {
            if !preserve_minimized {
                placement.minimized = false;
            }
            if slot_eligible
                && let Some(group) = app_group_id
                && !observed.window_slots.contains_key(&window_id)
            {
                let occupied = observed.occupied_slots_for_group(&group, Some(window_id));
                let next_slot = (0..8usize).find(|i| !occupied.contains(i)).unwrap_or(0);
                observed.window_slots.insert(window_id, (group, next_slot));
            }
            return Some(placement);
        }

        let topo = crate::window_layout_store::current_topology_key();
        if observed.active_topology.is_empty()
            || (observed.active_topology != topo && observed.attachments.is_empty())
        {
            observed.active_topology = topo.clone();
            observed.live_positions.clear();
        }
        if let Some(mut live) = observed.live_positions.get(&window_id).copied() {
            if !preserve_minimized {
                live.minimized = false;
            }
            return Some(live);
        }

        if !slot_eligible {
            return None;
        }

        let (Some(store), Some(group)) = (&self.layout_store, app_group_id.as_deref()) else {
            return None;
        };
        let occupied = observed.occupied_slots_for_group(group, Some(window_id));
        let fallback_work = crate::window_layout_store::cursor_monitor_work_area();
        let (slot_idx, placement) = store.resolve_app_placement(
            &self.config.backend_id,
            &topo,
            group,
            &occupied,
            fallback_work,
        )?;
        observed
            .window_slots
            .insert(window_id, (group.to_owned(), slot_idx));
        Some(placement)
    }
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
                        &observed.ignored_auto_map_apps,
                        Some(&observed.presented_attachments),
                        &observed.desktop_saved_windows,
                        observed.session_audio_allowed,
                        observed.session_mic_allowed,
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
            observed.desktop_transition_active = false;
            observed.desktop_saved_windows.clear();
            observed.last_source = None;
            observed.recent_tray_context = None;
            observed.tracked_tray_popup = None;
            observed.followup_intent = None;
            observed.media_controls.clear();
            for (_, tx) in std::mem::take(&mut observed.notification_requests) {
                let _ = tx.send(Err(reason.into()));
            }
            for (_, tx) in std::mem::take(&mut observed.tray_requests) {
                let _ = tx.send(Err(reason.into()));
            }
            for (_, tx) in std::mem::take(&mut observed.close_requests) {
                let _ = tx.send(Err(reason.into()));
            }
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
        crate::notification_bridge::clear_attempt(self.attempt.0);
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
                let mut clear_notifications = false;
                if authority_changed {
                    observed.reads.clear();
                    observed.launcher_icon_cache.clear();
                    observed.presented_attachments.clear();
                    observed.recent_tray_context = None;
                    observed.tracked_tray_popup = None;
                    observed.followup_intent = None;
                    for (_, tx) in std::mem::take(&mut observed.notification_requests) {
                        let _ = tx.send(Err("远端连接或授权已变化。".into()));
                    }
                    for (_, tx) in std::mem::take(&mut observed.tray_requests) {
                        let _ = tx.send(Err("远端连接或授权已变化。".into()));
                    }
                    for (_, tx) in std::mem::take(&mut observed.close_requests) {
                        let _ = tx.send(Err("远端连接或授权已变化。".into()));
                    }
                    if !source.remote_allowed || connection_changed {
                        clear_notifications = true;
                    }
                }
                if source.mapped_display.is_some() {
                    clear_notifications = true;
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
                    observed.desktop_transition_active = false;
                    observed.desktop_saved_windows.clear();
                    observed.active_topology = crate::window_layout_store::current_topology_key();
                }
                let in_desktop = source.mapped_display.is_some();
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
                    // Pause remote tray icon watching while in Full Desktop
                    // mode (the remote taskbar is directly visible) and resume
                    // automatically once the user exits desktop mode.
                    let watch_list: Vec<String> = if in_desktop {
                        Vec::new()
                    } else {
                        observed.enabled_tray_icons.iter().cloned().collect()
                    };
                    let needs_sync = (!watch_list.is_empty()
                        || observed.synced_tray_watch.is_some())
                        && observed.synced_tray_watch.as_deref() != Some(watch_list.as_slice());
                    if needs_sync && let Some((_, conn)) = connection {
                        observed.next_id = observed.next_id.wrapping_add(1).max(1);
                        tray_watch_sync = Some((observed.next_id, conn, watch_list));
                    }
                }
                if let Some(session_id) = source.session_id {
                    if observed
                        .last_session_id
                        .is_some_and(|prev| prev != session_id)
                    {
                        // Host restarted with a new session and ephemeral
                        // window IDs; drop cached per-window placements so
                        // unrelated windows do not inherit stale positions.
                        observed.live_positions.clear();
                        observed.window_slots.clear();
                    }
                    observed.last_session_id = Some(session_id);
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
                if source.connected
                    && source.remote_allowed
                    && !observed.desktop_saved_windows.is_empty()
                {
                    let before = observed.desktop_saved_windows.len();
                    observed.desktop_saved_windows.retain(|saved| {
                        source.windows.iter().any(|w| {
                            w.window_id == saved.window_id
                                && w.role == WindowRole::Independent
                                && !w.transient_popup
                                && !w.floating_overlay
                                && (w.visible || w.minimized)
                        })
                    });
                    if observed.desktop_saved_windows.len() != before {
                        observed.refresh_desktop_saved_snapshots(&source);
                    }
                }
                observed.last_source = Some((*source).clone());
                if source.connected
                    && source.remote_allowed
                    && source.mapped_display.is_none()
                    && !observed.desktop_transition_active
                    && observed.desktop_saved_windows.is_empty()
                {
                    observed.refresh_mapped_snapshots(&source);
                }
                let mut followup_open = None;
                let now = std::time::Instant::now();
                if let Some(recent) = &observed.recent_tray_context {
                    if !source.remote_allowed
                        || connection != Some(recent.session)
                        || now >= recent.expires
                    {
                        observed.recent_tray_context = None;
                    } else if let Some(popup) = source.windows.iter().find(|w| {
                        w.role == WindowRole::Independent
                            && w.transient_popup
                            && w.visible
                            && !w.minimized
                    }) {
                        let mut tracked = observed.recent_tray_context.take().expect("checked");
                        tracked.popup_window_id = popup.window_id;
                        tracked.expires = now + std::time::Duration::from_secs(30);
                        observed.tracked_tray_popup = Some(tracked);
                    }
                }
                if let Some(tracked) = &observed.tracked_tray_popup {
                    if !source.remote_allowed
                        || connection != Some(tracked.session)
                        || now >= tracked.expires
                    {
                        observed.tracked_tray_popup = None;
                    } else {
                        let popup_alive = source
                            .windows
                            .iter()
                            .any(|w| w.window_id == tracked.popup_window_id && w.visible);
                        if !popup_alive {
                            let tracked = observed.tracked_tray_popup.take().expect("checked");
                            observed.followup_intent = Some(activation::ActivationIntent {
                                session: tracked.session,
                                preferred_app_group_id: tracked.preferred_app_group_id,
                                preferred_app_name: tracked.preferred_app_name,
                                want_context: false,
                                allow_existing_fallback: false,
                                prior: tracked.prior,
                                created: now,
                                expires: now + std::time::Duration::from_millis(1_500),
                            });
                        }
                    }
                }
                if let Some(intent) = &observed.followup_intent {
                    if !source.remote_allowed
                        || connection != Some(intent.session)
                        || now >= intent.expires
                    {
                        observed.followup_intent = None;
                    } else if let Some((wid, is_popup)) =
                        activation::select_activation_target(intent, &source, now)
                    {
                        let session = intent.session;
                        observed.followup_intent = None;
                        followup_open =
                            Some((self.attempt.window(session.0, session.1, wid), is_popup));
                    }
                }
                let projected = self.config.project_state(
                    self.attempt,
                    &source,
                    &observed.enabled_tray_icons,
                    &observed.ignored_auto_map_apps,
                    Some(&observed.presented_attachments),
                    &observed.desktop_saved_windows,
                    observed.session_audio_allowed,
                    observed.session_mic_allowed,
                );
                drop(observed);
                if clear_notifications {
                    crate::notification_bridge::clear_attempt(self.attempt.0);
                }
                if let Some((window_token, is_popup)) = followup_open {
                    crate::tray_bridge::open_window_from_intent(window_token, is_popup);
                }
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
                } else if let Some(tx) = observed.notification_requests.remove(&id) {
                    let _ = tx.send(result.map(|()| None));
                } else if let Some(tx) = observed.tray_requests.remove(&id) {
                    let _ = tx.send(result.map(|()| (None, None)));
                } else if let Some(tx) = observed.close_requests.remove(&id) {
                    let _ = tx.send(result);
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
                    let key = self.attempt.window(session, connection, window_id);
                    if !crate::shell::request_remote_attention(&key) {
                        (self.attention)(key);
                    }
                }
            }
            EmbeddedEvent::NotificationPosted {
                connection_id,
                notification,
            } => {
                let forward = {
                    let state = self.observed.lock().unwrap();
                    let in_desktop = state
                        .last_source
                        .as_ref()
                        .is_some_and(|s| s.mapped_display.is_some());
                    (!in_desktop)
                        .then(|| {
                            state
                                .connection
                                .filter(|(_, current)| state.allowed && *current == connection_id)
                        })
                        .flatten()
                };
                if let Some((session, connection)) = forward {
                    let token = self.attempt.bind(format_args!(
                        "n-{session}-{connection}-{}",
                        notification.notification_id
                    ));
                    crate::notification_bridge::post(
                        self.attempt.0,
                        &self.config.name,
                        token,
                        notification,
                    );
                }
            }
            EmbeddedEvent::NotificationRemoved {
                connection_id,
                notification_id,
            } => {
                let matches = {
                    let state = self.observed.lock().unwrap();
                    state
                        .connection
                        .is_some_and(|(_, current)| current == connection_id)
                };
                if matches {
                    crate::notification_bridge::remove(self.attempt.0, notification_id);
                }
            }
            EmbeddedEvent::NotificationActivated {
                id,
                connection_id,
                window_id,
                ..
            } => {
                let mut state = self.observed.lock().unwrap();
                if let Some(tx) = state.notification_requests.remove(&id) {
                    if state.allowed
                        && state
                            .connection
                            .is_some_and(|(_, current)| current == connection_id)
                    {
                        let _ = tx.send(Ok(window_id));
                    } else {
                        let _ = tx.send(Err("远端连接或授权已变化。".into()));
                    }
                }
            }
            EmbeddedEvent::TrayIconActivated {
                id,
                connection_id,
                anchor,
                popup_window_id,
                ..
            } => {
                let mut state = self.observed.lock().unwrap();
                if let Some(tx) = state.tray_requests.remove(&id) {
                    if state.allowed
                        && state
                            .connection
                            .is_some_and(|(_, current)| current == connection_id)
                    {
                        let _ = tx.send(Ok((anchor, popup_window_id)));
                    } else {
                        let _ = tx.send(Err("远端连接或授权已变化。".into()));
                    }
                }
            }
            EmbeddedEvent::MediaControlsChanged {
                connection_id,
                controls,
            } => {
                type MediaInvoker =
                    Arc<dyn Fn(anyremote_session::MediaControlAction) + Send + Sync>;
                type MediaUpdateList =
                    Vec<(String, Option<anyremote_session::WindowMediaControls>)>;
                type MediaSessionList =
                    Vec<(String, anyremote_session::WindowMediaControls, MediaInvoker)>;
                let (updates, all_sessions): (MediaUpdateList, MediaSessionList) = {
                    let mut observed = self.observed.lock().unwrap();
                    let Some((session, current)) = observed
                        .connection
                        .filter(|(_, c)| observed.allowed && *c == connection_id)
                    else {
                        return;
                    };
                    let next: BTreeMap<u64, anyremote_session::WindowMediaControls> =
                        controls.into_iter().map(|c| (c.window_id, c)).collect();
                    let previous = std::mem::replace(&mut observed.media_controls, next.clone());
                    let mut diff = Vec::new();
                    let mut sessions = Vec::with_capacity(next.len());
                    for (&window_id, ctrl) in &next {
                        let key = self.attempt.window(session, current, window_id);
                        if previous.get(&window_id) != Some(ctrl) {
                            diff.push((key.clone(), Some(ctrl.clone())));
                        }
                        let observer = Arc::clone(self);
                        let invoker: Arc<
                            dyn Fn(anyremote_session::MediaControlAction) + Send + Sync,
                        > = Arc::new(move |action| {
                            observer.invoke_media_control(window_id, action);
                        });
                        sessions.push((key, ctrl.clone(), invoker));
                    }
                    for &window_id in previous.keys() {
                        if !next.contains_key(&window_id) {
                            diff.push((self.attempt.window(session, current, window_id), None));
                        }
                    }
                    (diff, sessions)
                };
                for (key, ctrl) in updates {
                    crate::shell::apply_remote_media_controls(&key, ctrl);
                }
                crate::shell::sync_unmapped_remote_media_controls(all_sessions);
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
                let (connection, cached_media) = {
                    let observed = self.observed.lock().unwrap();
                    (
                        observed.connection,
                        observed.media_controls.get(&window_id).cloned(),
                    )
                };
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
                    let key = self.attempt.window(session, connection, window_id);
                    let observer = Arc::clone(self);
                    let invoker: Arc<dyn Fn(anyremote_session::MediaControlAction) + Send + Sync> =
                        Arc::new(move |action| {
                            observer.invoke_media_control(window_id, action);
                        });
                    if let Err(error) = crate::shell::identify_remote_viewer(
                        hwnd,
                        &self.config.backend_id,
                        &group_identity,
                        Some(&key),
                        None,
                        Some(invoker),
                    ) {
                        diagnostic!("Cannot group remote viewer: {error}");
                    } else {
                        if !crate::shell::has_remote_viewer_icon(&key) {
                            (self.invalidate)(key.clone(), WindowAssetKind::Icon);
                        }
                        if cached_media.is_some() {
                            crate::shell::apply_remote_media_controls(&key, cached_media);
                        }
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
                    None,
                ) {
                    diagnostic!("Cannot group remote desktop: {error}");
                }
                if let Some(key) = display_key {
                    crate::desktop_bar::attach(
                        windows::Win32::Foundation::HWND(hwnd as _),
                        self.config.name.clone(),
                        self.config.appearance.color_rgb(),
                        key,
                    );
                }
            }
            EmbeddedEvent::WindowPositionChanged {
                connection_id,
                window_id,
                placement,
            } => {
                let topo = crate::window_layout_store::current_topology_key();
                let persist = {
                    let mut observed = self.observed.lock().unwrap();
                    if !observed
                        .connection
                        .is_some_and(|(_, current)| current == connection_id)
                    {
                        return;
                    }
                    if observed.active_topology.is_empty() {
                        observed.active_topology = topo.clone();
                    } else if observed.active_topology != topo {
                        // A live display topology change occurred (e.g. VR
                        // glasses plugged or unplugged) and DisplayTopologyChanged
                        // has not finished restoring layouts yet; ignore Windows's
                        // transient reposition bounds so saved layouts under the
                        // incoming topology are never overwritten.
                        return;
                    }
                    // Minimized windows report Win32's rcNormalPosition (which
                    // is stale pre-snap floating bounds for Windows Snap /
                    // FancyZones windows). Keep the previously recorded live
                    // normal bounds while updating minimized/maximized flags,
                    // and never overwrite the persisted layout store while minimized.
                    let effective_live = if placement.minimized
                        && let Some(prev) = observed.live_positions.get(&window_id).copied()
                    {
                        anyremote_debug_client::MappedWindowPlacement {
                            bounds: prev.bounds,
                            maximized: placement.maximized,
                            minimized: true,
                        }
                    } else {
                        placement
                    };
                    observed.live_positions.insert(window_id, effective_live);
                    let source_window = observed
                        .last_source
                        .as_ref()
                        .and_then(|s| s.windows.iter().find(|w| w.window_id == window_id));
                    let slot_eligible = source_window.map_or_else(
                        || observed.window_slots.contains_key(&window_id),
                        is_layout_slot_window,
                    );
                    let slot = if !placement.minimized && slot_eligible {
                        let app_group_id = observed
                            .window_slots
                            .get(&window_id)
                            .map(|(g, _)| g.clone())
                            .or_else(|| source_window.and_then(|w| w.app_group_id.clone()));
                        app_group_id.map(|group| {
                            let idx = if let Some((_, existing)) =
                                observed.window_slots.get(&window_id)
                            {
                                *existing
                            } else {
                                let occupied =
                                    observed.occupied_slots_for_group(&group, Some(window_id));
                                let next_slot =
                                    (0..8usize).find(|i| !occupied.contains(i)).unwrap_or(0);
                                observed
                                    .window_slots
                                    .insert(window_id, (group.clone(), next_slot));
                                next_slot
                            };
                            (group, idx)
                        })
                    } else {
                        None
                    };
                    if let Some(src) = observed.last_source.clone()
                        && src.connected
                        && src.remote_allowed
                        && src.mapped_display.is_none()
                    {
                        observed.refresh_mapped_snapshots(&src);
                    }
                    slot
                };
                if let (Some(store), Some((group, slot_idx))) = (&self.layout_store, persist) {
                    store.record_app_placement(
                        &self.config.backend_id,
                        &topo,
                        &group,
                        slot_idx,
                        placement,
                    );
                }
            }
            EmbeddedEvent::DisplayTopologyChanged { connection_id } => {
                let topo = crate::window_layout_store::current_topology_key();
                let open_windows: Option<Vec<(u64, String, usize)>> = {
                    let mut observed = self.observed.lock().unwrap();
                    if !observed
                        .connection
                        .is_some_and(|(_, current)| current == connection_id)
                        || !observed.allowed
                    {
                        return;
                    }
                    let topology_changed = observed.active_topology != topo;
                    observed.active_topology = topo.clone();
                    if !topology_changed {
                        None
                    } else {
                        observed.live_positions.clear();
                        let attachments = observed.attachments.clone();
                        let mut list = Vec::new();
                        for att in attachments
                            .iter()
                            .filter(|a| a.connection_id == connection_id)
                        {
                            let Some(window_id) = att.target.window_id() else {
                                continue;
                            };
                            let Some((is_slot_eligible, app_group_id)) = observed
                                .last_source
                                .as_ref()
                                .and_then(|s| s.windows.iter().find(|w| w.window_id == window_id))
                                .map(|win| (is_layout_slot_window(win), win.app_group_id.clone()))
                            else {
                                continue;
                            };
                            if !is_slot_eligible {
                                continue;
                            }
                            let Some((group, slot_idx)) =
                                observed.window_slots.get(&window_id).cloned().or_else(|| {
                                    let group = app_group_id?;
                                    let occupied =
                                        observed.occupied_slots_for_group(&group, Some(window_id));
                                    let next_slot =
                                        (0..8usize).find(|i| !occupied.contains(i)).unwrap_or(0);
                                    observed
                                        .window_slots
                                        .insert(window_id, (group.clone(), next_slot));
                                    Some((group, next_slot))
                                })
                            else {
                                continue;
                            };
                            list.push((window_id, group, slot_idx));
                        }
                        Some(list)
                    }
                };
                let placements: Vec<(u64, anyremote_debug_client::MappedWindowPlacement)> =
                    match (open_windows, &self.layout_store) {
                        (Some(list), Some(store)) => list
                            .into_iter()
                            .filter_map(|(window_id, group, slot_idx)| {
                                store
                                    .resolve_exact_slot_placement(
                                        &self.config.backend_id,
                                        &topo,
                                        &group,
                                        slot_idx,
                                    )
                                    .map(|placement| (window_id, placement))
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                if !placements.is_empty() {
                    let mut observed = self.observed.lock().unwrap();
                    if observed
                        .connection
                        .is_some_and(|(_, current)| current == connection_id)
                    {
                        for &(window_id, placement) in &placements {
                            observed.live_positions.insert(window_id, placement);
                        }
                    }
                }
                if let Some(runtime) = self.runtime.upgrade() {
                    let guard = runtime.lock().unwrap();
                    if let Some(client) = guard.client.as_ref() {
                        let _ = client.apply_window_placements(connection_id, placements);
                    }
                }
            }
            EmbeddedEvent::DesktopMonitorChanged { monitor_bounds, .. } => {
                if let Some(store) = &self.layout_store {
                    let topo = crate::window_layout_store::current_topology_key();
                    store.record_desktop_monitor(&self.config.backend_id, &topo, monitor_bounds);
                }
            }
            EmbeddedEvent::DesktopSuspendedWindowClosed {
                connection_id,
                window_id,
            } => {
                let projected = {
                    let mut observed = self.observed.lock().unwrap();
                    if !observed
                        .connection
                        .is_some_and(|(_, current)| current == connection_id)
                    {
                        return;
                    }
                    let before = observed.desktop_saved_windows.len();
                    observed
                        .desktop_saved_windows
                        .retain(|saved| saved.window_id != window_id);
                    observed.live_positions.remove(&window_id);
                    if observed.desktop_saved_windows.len() != before {
                        let source = observed.last_source.clone();
                        if let Some(src) = &source {
                            observed.refresh_desktop_saved_snapshots(src);
                        }
                        source.as_ref().map(|source| {
                            self.config.project_state(
                                self.attempt,
                                source,
                                &observed.enabled_tray_icons,
                                &observed.ignored_auto_map_apps,
                                Some(&observed.presented_attachments),
                                &observed.desktop_saved_windows,
                                observed.session_audio_allowed,
                                observed.session_mic_allowed,
                            )
                        })
                    } else {
                        None
                    }
                };
                if let Some(dir) = projected {
                    (self.publish)(dir);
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

    fn invoke_media_control(&self, window_id: u64, action: anyremote_session::MediaControlAction) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let req = {
            let mut observed = self.observed.lock().unwrap();
            let Some((_, conn)) = observed.connection else {
                return;
            };
            if !observed.allowed {
                return;
            }
            observed.next_id = observed.next_id.wrapping_add(1).max(1);
            (observed.next_id, conn)
        };
        let guard = runtime.lock().unwrap();
        if let Some(client) = &guard.client
            && let Err(error) = client.desktop_action(
                req.0,
                req.1,
                anyremote_debug_client::DesktopAction::InvokeMediaControl { window_id, action },
            )
        {
            diagnostic!("Cannot invoke remote media control: {error:#}");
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
            let watch_list: Vec<String> = if observed
                .last_source
                .as_ref()
                .is_some_and(|s| s.mapped_display.is_some())
            {
                Vec::new()
            } else {
                observed.enabled_tray_icons.iter().cloned().collect()
            };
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
    explicit_desktop_exit: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) struct ExplicitDesktopExitGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ExplicitDesktopExitGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Default)]
struct Runtime {
    client: Option<EmbeddedClient>,
    shutdown: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrayActivationOutcome {
    Window { window_id: String, is_popup: bool },
    HidUnmapped { backend_id: String },
    None,
}

enum ActivationWait {
    Target(u64, bool),
    HidUnmapped,
    None,
}

impl RemoteSession {
    pub(crate) fn new(
        config: RemoteConfig,
        attempt: Attempt,
        layout_store: Option<Arc<crate::window_layout_store::WindowLayoutStore>>,
        publish: impl Fn(Directory) + Send + Sync + 'static,
        invalidate: impl Fn(String, WindowAssetKind) + Send + Sync + 'static,
        attention: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        let runtime = Arc::new(Mutex::default());
        let initial_desired: std::collections::BTreeSet<String> =
            config.mapped_tray_icons.iter().cloned().collect();
        let initial_ignored: std::collections::BTreeSet<String> =
            config.ignored_auto_map_apps.iter().cloned().collect();
        let initial_allow_audio = config.allow_audio;
        let initial_allow_microphone = config.allow_microphone;
        let observer = Arc::new(Observer {
            config,
            attempt,
            layout_store,
            retired: Default::default(),
            runtime: Arc::downgrade(&runtime),
            observed: Mutex::new(Observation {
                desired_tray_icons: initial_desired,
                ignored_auto_map_apps: initial_ignored,
                session_audio_allowed: initial_allow_audio,
                session_mic_allowed: initial_allow_microphone,
                active_topology: crate::window_layout_store::current_topology_key(),
                ..Observation::default()
            }),
            publish: Box::new(publish),
            invalidate: Box::new(invalidate),
            attention: Box::new(attention),
        });
        Self {
            observer,
            runtime,
            mapping_operation: Arc::default(),
            thumbnail_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            metadata_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            explicit_desktop_exit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn begin_explicit_desktop_exit(&self) -> ExplicitDesktopExitGuard {
        self.explicit_desktop_exit
            .store(true, std::sync::atomic::Ordering::Release);
        ExplicitDesktopExitGuard(self.explicit_desktop_exit.clone())
    }

    pub(crate) fn is_explicit_desktop_exit(&self) -> bool {
        self.explicit_desktop_exit
            .load(std::sync::atomic::Ordering::Acquire)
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
                ignored_auto_map_apps,
                enabled_tray_icons,
                synced_tray_watch,
                presented_attachments,
                desktop_saved_windows,
                session_audio_allowed,
                session_mic_allowed,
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
                ignored_auto_map_apps,
                Some(presented_attachments),
                desktop_saved_windows,
                *session_audio_allowed,
                *session_mic_allowed,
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
                        &observed.ignored_auto_map_apps,
                        Some(&observed.presented_attachments),
                        &observed.desktop_saved_windows,
                        observed.session_audio_allowed,
                        observed.session_mic_allowed,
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
        local_anchor: Option<[i32; 2]>,
    ) -> Result<TrayActivationOutcome, String> {
        let (session, raw_icon_id, in_desktop, mut intent) = {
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
            let (in_desktop, prior, preferred_app_group_id, preferred_app_name) =
                match &observed.last_source {
                    Some(src) => {
                        let meta = src
                            .tray_icons
                            .as_ref()
                            .and_then(|icons| icons.iter().find(|i| i.icon_id == raw_id));
                        (
                            src.mapped_display.is_some(),
                            activation::snapshot_prior_windows(src),
                            meta.and_then(|i| i.app_group_id.clone()),
                            meta.and_then(|i| i.app_name.clone()),
                        )
                    }
                    None => (false, Default::default(), None, None),
                };
            let want_context = matches!(
                action,
                anyremote_session::TrayIconAction::ContextClick
                    | anyremote_session::TrayIconAction::Hover
            );
            let now = std::time::Instant::now();
            let intent = activation::ActivationIntent {
                session: (session, connection),
                preferred_app_group_id,
                preferred_app_name,
                want_context,
                allow_existing_fallback: !want_context,
                prior,
                created: now,
                expires: now + std::time::Duration::from_millis(1_500),
            };
            ((session, connection), raw_id, in_desktop, intent)
        };

        if intent.want_context && !in_desktop {
            if let Some(local) = local_anchor {
                let guard = self.runtime.lock().unwrap();
                if let Some(client) = guard.client.as_ref() {
                    let _ = client.hint_local_tray_anchor(local);
                }
            }
            if action == anyremote_session::TrayIconAction::ContextClick {
                let mut observed = self.observer.observed.lock().unwrap();
                if observed.connection == Some(session) && observed.allowed {
                    let now = std::time::Instant::now();
                    observed.recent_tray_context = Some(activation::TrackedTrayPopup {
                        session,
                        popup_window_id: 0,
                        preferred_app_group_id: intent.preferred_app_group_id.clone(),
                        preferred_app_name: intent.preferred_app_name.clone(),
                        prior: intent.prior.clone(),
                        expires: now + std::time::Duration::from_secs(3),
                    });
                }
            }
        }

        let (remote_anchor, popup_window_id) = self
            .send_tray_action(
                session,
                anyremote_debug_client::DesktopAction::ActivateTrayIcon {
                    icon_id: raw_icon_id,
                    action,
                },
            )
            .await?;

        if in_desktop || action == anyremote_session::TrayIconAction::HoverLeave {
            return Ok(TrayActivationOutcome::None);
        }

        if intent.want_context {
            if let (Some(wid), Some(local)) = (popup_window_id, local_anchor) {
                let guard = self.runtime.lock().unwrap();
                if let Some(client) = guard.client.as_ref() {
                    let _ = client.hint_popup_anchor(
                        wid,
                        anyremote_debug_client::PopupAnchor {
                            local,
                            remote: remote_anchor,
                        },
                    );
                }
            }
            if action == anyremote_session::TrayIconAction::ContextClick
                && let Some(wid) = popup_window_id
            {
                let mut observed = self.observer.observed.lock().unwrap();
                if observed.connection == Some(session) && observed.allowed {
                    let now = std::time::Instant::now();
                    let prior = observed
                        .last_source
                        .as_ref()
                        .map(activation::snapshot_prior_windows)
                        .unwrap_or_else(|| intent.prior.clone());
                    observed.recent_tray_context = None;
                    observed.tracked_tray_popup = Some(activation::TrackedTrayPopup {
                        session,
                        popup_window_id: wid,
                        preferred_app_group_id: intent.preferred_app_group_id,
                        preferred_app_name: intent.preferred_app_name,
                        prior,
                        expires: now + std::time::Duration::from_secs(30),
                    });
                }
            }
            // Context menus and hover flyouts auto-map directly in `RelatedWindows`
            // on `WindowOpened` using `popup_anchor_remote` + `last_local_tray_anchor`,
            // avoiding any round-trip wait or `mapping_operation` lock contention.
            return Ok(TrayActivationOutcome::None);
        }

        // Start both the existing-window fallback grace and the overall
        // discovery budget AFTER the host confirms the tray click (temporary
        // promotion onto Shell_TrayWnd can take up to 400 ms; leaving `created`
        // pre-click would fire Pass 2 immediately on the stale pre-click
        // catalog before a toggle-hide/minimize update arrives).
        let post_click = std::time::Instant::now();
        intent.created = post_click;
        intent.expires = post_click + std::time::Duration::from_millis(1_500);

        match self.await_activation_intent(intent).await {
            ActivationWait::Target(wid, is_popup) => Ok(TrayActivationOutcome::Window {
                window_id: self.attempt().window(session.0, session.1, wid),
                is_popup,
            }),
            ActivationWait::HidUnmapped => Ok(TrayActivationOutcome::HidUnmapped {
                backend_id: self.observer.config.backend_id.clone(),
            }),
            ActivationWait::None => Ok(TrayActivationOutcome::None),
        }
    }

    async fn send_tray_action(
        &self,
        session: (u64, u64),
        action: anyremote_debug_client::DesktopAction,
    ) -> Result<TrayActivationResult, String> {
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut observed = self.observer.observed.lock().unwrap();
            if observed.connection != Some(session) || !observed.allowed {
                return Err("远端会话或授权已变化。".into());
            }
            observed.next_id = observed.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = observed.next_id;
            let (tx, rx) = oneshot::channel();
            client
                .desktop_action(id, session.1, action)
                .map_err(|error| error.to_string())?;
            observed.tray_requests.insert(id, tx);
            rx
        };
        completed
            .await
            .map_err(|_| "Windows Remote 已关闭。".to_string())?
    }

    pub(crate) async fn activate_notification(
        &self,
        local: &str,
        app_group_id: Option<String>,
        app_name: Option<String>,
    ) -> Result<Option<(String, bool)>, String> {
        let ((session, notification_id, in_desktop), mut intent) = {
            let observed = self.observer.observed.lock().unwrap();
            let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
            if !observed.allowed {
                return Err("远端当前不允许通知操作。".into());
            }
            let notif_id: u32 = local
                .strip_prefix(&format!("n-{session}-{connection}-"))
                .and_then(|s| s.parse().ok())
                .ok_or("远端通知或会话已变化。")?;
            let (in_desktop, prior) = match &observed.last_source {
                Some(src) => (
                    src.mapped_display.is_some(),
                    activation::snapshot_prior_windows(src),
                ),
                None => (false, Default::default()),
            };
            let now = std::time::Instant::now();
            let intent = activation::ActivationIntent {
                session: (session, connection),
                preferred_app_group_id: app_group_id,
                preferred_app_name: app_name,
                want_context: false,
                allow_existing_fallback: true,
                prior,
                created: now,
                expires: now + std::time::Duration::from_millis(4_500),
            };
            (((session, connection), notif_id, in_desktop), intent)
        };

        let activated_window = match self
            .send_notification_action(
                session,
                anyremote_debug_client::DesktopAction::ActivateNotification(notification_id),
            )
            .await
        {
            Ok(window) => window,
            Err(err) => {
                // If the host notification vanished right as the user clicked
                // the local banner (for example replaced or auto-expired by the
                // remote app), still try bringing up a live matching window
                // using the cached app metadata rather than silently dropping
                // the click.
                if !in_desktop
                    && (intent.preferred_app_group_id.is_some()
                        || intent.preferred_app_name.is_some())
                {
                    let fallback = {
                        let observed = self.observer.observed.lock().unwrap();
                        observed.last_source.as_ref().and_then(|src| {
                            let mut instant_intent = intent.clone();
                            instant_intent.created = std::time::Instant::now()
                                .checked_sub(std::time::Duration::from_secs(1))
                                .unwrap_or(instant_intent.created);
                            instant_intent.expires =
                                std::time::Instant::now() + std::time::Duration::from_secs(1);
                            activation::select_activation_target(
                                &instant_intent,
                                src,
                                std::time::Instant::now(),
                            )
                        })
                    };
                    if let Some((wid, is_popup)) = fallback {
                        return Ok(Some((
                            self.attempt().window(session.0, session.1, wid),
                            is_popup,
                        )));
                    }
                }
                return Err(err);
            }
        };

        if in_desktop {
            return Ok(None);
        }

        if let Some(wid) = activated_window {
            return Ok(Some((
                self.attempt().window(session.0, session.1, wid),
                false,
            )));
        }

        // Start both the fallback grace and cold-launch budget AFTER the host
        // confirms activation so slower UWP targets (such as Windows Settings
        // from a Windows Update toast) have the full window to launch and uncloak.
        let post_activate = std::time::Instant::now();
        intent.created = post_activate;
        intent.expires = post_activate + std::time::Duration::from_millis(4_500);

        if let ActivationWait::Target(wid, is_popup) = self.await_activation_intent(intent).await {
            return Ok(Some((
                self.attempt().window(session.0, session.1, wid),
                is_popup,
            )));
        }
        Ok(None)
    }

    pub(crate) async fn dismiss_notification(&self, local: &str) -> Result<(), String> {
        let (session, notification_id) = {
            let observed = self.observer.observed.lock().unwrap();
            let (session, connection) = observed.connection.ok_or("Windows Remote 未连接。")?;
            if !observed.allowed {
                return Ok(());
            }
            let notif_id: u32 = local
                .strip_prefix(&format!("n-{session}-{connection}-"))
                .and_then(|s| s.parse().ok())
                .ok_or("远端通知或会话已变化。")?;
            ((session, connection), notif_id)
        };
        let _ = self
            .send_notification_action(
                session,
                anyremote_debug_client::DesktopAction::DismissNotification(notification_id),
            )
            .await?;
        Ok(())
    }

    async fn send_notification_action(
        &self,
        session: (u64, u64),
        action: anyremote_debug_client::DesktopAction,
    ) -> Result<Option<u64>, String> {
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut observed = self.observer.observed.lock().unwrap();
            if observed.connection != Some(session) || !observed.allowed {
                return Err("远端会话或授权已变化。".into());
            }
            observed.next_id = observed.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
            let id = observed.next_id;
            let (tx, rx) = oneshot::channel();
            client
                .desktop_action(id, session.1, action)
                .map_err(|error| error.to_string())?;
            observed.notification_requests.insert(id, tx);
            rx
        };
        completed
            .await
            .map_err(|_| "Windows Remote 已关闭。".to_string())?
    }

    async fn await_activation_intent(
        &self,
        intent: activation::ActivationIntent,
    ) -> ActivationWait {
        loop {
            let now = std::time::Instant::now();
            if now >= intent.expires {
                return ActivationWait::None;
            }
            {
                let observed = self.observer.observed.lock().unwrap();
                if observed.connection != Some(intent.session) || !observed.allowed {
                    return ActivationWait::None;
                }
                if let Some(src) = &observed.last_source {
                    if let Some((wid, is_popup)) =
                        activation::select_activation_target(&intent, src, now)
                    {
                        return ActivationWait::Target(wid, is_popup);
                    }
                    if activation::hid_unmapped_prior_window(&intent, src, now) {
                        return ActivationWait::HidUnmapped;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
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
        let layout_store = self.observer.layout_store.clone();
        let backend_id = config.backend_id.clone();
        let placement_resolver: anyremote_debug_client::PlacementResolver =
            Arc::new(move |window| {
                let store = layout_store.as_ref()?;
                if !is_layout_slot_window(window)
                    || !window.frame.is_some_and(|f| f.can_resize && f.can_maximize)
                {
                    return None;
                }
                let group = window.app_group_id.as_deref()?;
                let topo = crate::window_layout_store::current_topology_key();
                let fallback_work = crate::window_layout_store::cursor_monitor_work_area();
                store
                    .resolve_app_placement(
                        &backend_id,
                        &topo,
                        group,
                        &std::collections::BTreeSet::new(),
                        fallback_work,
                    )
                    .map(|(_, placement)| placement)
            });
        match EmbeddedClient::start_for_launcher_with_placement(
            config.address,
            config.identity.clone(),
            config.software,
            placement_resolver,
            move |event| events.event(event),
        ) {
            Ok(embedded) => {
                let (audio_allowed, mic_allowed, mic_device_id, ignored_apps) = {
                    let observed = self.observer.observed.lock().unwrap();
                    (
                        observed.session_audio_allowed,
                        observed.session_mic_allowed,
                        observed.session_mic_device_id.clone(),
                        observed
                            .ignored_auto_map_apps
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>(),
                    )
                };
                let _ = embedded.configure_session_audio(audio_allowed);
                let _ = embedded.configure_session_microphone(mic_allowed, mic_device_id);
                let _ = embedded.configure_auto_map_ignored_apps(ignored_apps);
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

    pub(crate) fn set_session_audio(&self, allowed: bool) {
        let projected = {
            let mut observed = self.observer.observed.lock().unwrap();
            observed.session_audio_allowed = allowed;
            observed.last_source.as_ref().map(|source| {
                self.observer.config.project_state(
                    self.attempt(),
                    source,
                    &observed.enabled_tray_icons,
                    &observed.ignored_auto_map_apps,
                    Some(&observed.presented_attachments),
                    &observed.desktop_saved_windows,
                    allowed,
                    observed.session_mic_allowed,
                )
            })
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.configure_session_audio(allowed);
        }
        if let Some(dir) = projected {
            (self.observer.publish)(dir);
        }
    }

    pub(crate) fn set_session_microphone(&self, allowed: bool, device_id: Option<String>) {
        let projected = {
            let mut observed = self.observer.observed.lock().unwrap();
            observed.session_mic_allowed = allowed;
            observed.session_mic_device_id = device_id.clone();
            observed.last_source.as_ref().map(|source| {
                self.observer.config.project_state(
                    self.attempt(),
                    source,
                    &observed.enabled_tray_icons,
                    &observed.ignored_auto_map_apps,
                    Some(&observed.presented_attachments),
                    &observed.desktop_saved_windows,
                    observed.session_audio_allowed,
                    allowed,
                )
            })
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.configure_session_microphone(allowed, device_id);
        }
        if let Some(dir) = projected {
            (self.observer.publish)(dir);
        }
    }

    pub(crate) fn set_window_auto_map_ignored(
        &self,
        local: &str,
        ignored: bool,
    ) -> Result<(String, Vec<String>), String> {
        let (_, window_id) = self.mapping_target(local, "w")?;
        let (desired, projected) = {
            let mut observed = self.observer.observed.lock().unwrap();
            let Observation {
                last_source,
                ignored_auto_map_apps,
                enabled_tray_icons,
                presented_attachments,
                desktop_saved_windows,
                session_audio_allowed,
                session_mic_allowed,
                ..
            } = &mut *observed;
            let Some(source) = last_source.as_ref() else {
                return Err("远端窗口列表尚未就绪。".into());
            };
            let Some(info) = source.windows.iter().find(|w| w.window_id == window_id) else {
                return Err("这个窗口已不可用，请刷新窗口列表。".into());
            };
            let app_key = anyremote_debug_client::auto_map_app_key(info)
                .ok_or("该窗口缺少稳定的应用标识，暂无法配置自动映射黑名单。")?;
            if ignored {
                ignored_auto_map_apps.insert(app_key);
            } else {
                ignored_auto_map_apps.remove(&app_key);
            }
            let desired: Vec<String> = ignored_auto_map_apps.iter().cloned().collect();
            let projected = self.observer.config.project_state(
                self.attempt(),
                source,
                enabled_tray_icons,
                ignored_auto_map_apps,
                Some(presented_attachments),
                desktop_saved_windows,
                *session_audio_allowed,
                *session_mic_allowed,
            );
            (desired, projected)
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.configure_auto_map_ignored_apps(desired.clone());
        }
        (self.observer.publish)(projected);
        Ok((self.backend_id().to_owned(), desired))
    }

    pub(crate) fn set_microphone_device(&self, device_id: Option<String>) {
        let allowed = {
            let mut observed = self.observer.observed.lock().unwrap();
            observed.session_mic_device_id = device_id.clone();
            observed.session_mic_allowed
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.configure_session_microphone(allowed, device_id);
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

    pub(crate) async fn open_tray(&self, id: &str) -> Result<PresentedView, String> {
        let operation = tokio::time::timeout(
            std::time::Duration::from_millis(1_500),
            self.mapping_operation.clone().lock_owned(),
        )
        .await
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
        let (in_desktop, already_open, placement_hint) = {
            let mut state = self.observer.observed.lock().unwrap();
            let targets = || {
                state
                    .attachments
                    .iter()
                    .filter(|a| a.connection_id == session.1)
            };
            let desktop = targets().any(|a| a.target.window_id().is_none());
            let existing = targets().any(|a| a.target.window_id() == Some(window));
            let hint = if existing {
                None
            } else {
                state.presentation.creating(Target::Window(window));
                self.observer
                    .resolve_placement_hint(&mut state, window, None, false)
            };
            (desktop, existing, hint)
        };
        if let Some(placement) = placement_hint {
            let guard = self.runtime.lock().unwrap();
            if let Some(client) = guard.client.as_ref() {
                let _ = client.hint_window_placement(window, placement);
            }
        }
        if in_desktop {
            self.observer
                .observed
                .lock()
                .unwrap()
                .desktop_saved_windows
                .retain(|saved| saved.window_id != window);
            if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
                let _ = client.set_desktop_window_suspend(false);
            }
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
        if let Some(attachment) = self.target_attachment(session.1, Target::Window(window)) {
            return self
                .mapping_step(session, None, |c, id| {
                    c.close_view(id, session.1, attachment)
                })
                .await;
        }
        // Unmapping a mapped window that is currently suspended in-place across
        // Full Desktop mode removes its frozen local HWND immediately.
        let projected = {
            let mut observed = self.observer.observed.lock().unwrap();
            let before = observed.desktop_saved_windows.len();
            observed
                .desktop_saved_windows
                .retain(|saved| saved.window_id != window);
            if observed.desktop_saved_windows.len() == before {
                return Err("远端窗口映射已关闭。".into());
            }
            observed.live_positions.remove(&window);
            let source = observed.last_source.clone();
            if let Some(src) = &source {
                observed.refresh_desktop_saved_snapshots(src);
            }
            source.as_ref().map(|source| {
                self.observer.config.project_state(
                    self.attempt(),
                    source,
                    &observed.enabled_tray_icons,
                    &observed.ignored_auto_map_apps,
                    Some(&observed.presented_attachments),
                    &observed.desktop_saved_windows,
                    observed.session_audio_allowed,
                    observed.session_mic_allowed,
                )
            })
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.drop_desktop_suspended_window(window);
        }
        if let Some(dir) = projected {
            (self.observer.publish)(dir);
        }
        Ok(())
    }

    pub(crate) async fn request_remote_window_close(&self, id: &str) -> Result<(), String> {
        const CLOSE_OBSERVATION_RETRIES: usize = 5;
        const CLOSE_OBSERVATION_RETRY_DELAY: std::time::Duration =
            std::time::Duration::from_millis(40);

        for attempt in 0..=CLOSE_OBSERVATION_RETRIES {
            match self.request_remote_window_close_once(id).await {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < CLOSE_OBSERVATION_RETRIES
                        && error.contains("window changed during observation") =>
                {
                    tokio::time::sleep(CLOSE_OBSERVATION_RETRY_DELAY).await;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("bounded close retry loop always returns")
    }

    async fn request_remote_window_close_once(&self, id: &str) -> Result<(), String> {
        let ((_, conn), window) = self.mapping_target(id, "w")?;
        let (req_id, done) = {
            let mut observed = self.observer.observed.lock().unwrap();
            if !observed.allowed {
                return Err("远端当前不允许关闭窗口。".into());
            }
            observed.next_id = observed.next_id.wrapping_add(1).max(1);
            let req_id = observed.next_id;
            let (tx, rx) = oneshot::channel();
            observed.close_requests.insert(req_id, tx);
            (req_id, rx)
        };
        let sent = {
            let guard = self.runtime.lock().unwrap();
            match guard.client.as_ref() {
                Some(client) => client
                    .desktop_action(
                        req_id,
                        conn,
                        anyremote_debug_client::DesktopAction::CloseWindow(window),
                    )
                    .map_err(|error| error.to_string()),
                None => Err("Windows Remote 未连接。".into()),
            }
        };
        if let Err(error) = sent {
            self.observer
                .observed
                .lock()
                .unwrap()
                .close_requests
                .remove(&req_id);
            return Err(error);
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), done).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("远端关闭窗口请求已取消。".into()),
            Err(_) => {
                self.observer
                    .observed
                    .lock()
                    .unwrap()
                    .close_requests
                    .remove(&req_id);
                Err("等待远端关闭窗口响应超时。".into())
            }
        }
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
            match self
                .open_target(operation, session, Target::Display(display), None)
                .await
            {
                Ok(presented) => return Ok(Some(presented)),
                Err(error) => {
                    self.rollback_failed_desktop_entry().await;
                    return Err(error);
                }
            }
        }
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.set_desktop_window_suspend(false);
        }
        self.mapping_step(session, None, |c, id| {
            c.select(id, session.1, EmbeddedIntent::CloseDisplay(display))
        })
        .await?;
        Ok(None)
    }

    async fn rollback_failed_desktop_entry(&self) {
        {
            let mut observed = self.observer.observed.lock().unwrap();
            observed.desktop_transition_active = false;
        }
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.set_desktop_window_suspend(false);
        }
        let _ = self.restore_after_desktop_close().await;
        self.restore_parked_after_desktop().await;
    }

    pub(crate) async fn restore_after_desktop_close(
        &self,
    ) -> Result<Option<PresentedView>, String> {
        self.restore_primary_saved_window(false).await
    }

    /// Transitions directly from Full Desktop mode back to the primary
    /// previously-mapped APP window while the fullscreen viewer still holds
    /// local foreground rights, avoiding an intermediate desktop switch that
    /// would surrender foreground lock to another app on the origin desktop.
    pub(crate) async fn restore_from_desktop(&self) -> Result<Option<PresentedView>, String> {
        self.restore_primary_saved_window(true).await
    }

    async fn restore_primary_saved_window(
        &self,
        allow_in_desktop: bool,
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
            if in_desktop && !allow_in_desktop {
                return Ok(None);
            }
            let live_windows: std::collections::BTreeSet<u64> = observed
                .last_source
                .as_ref()
                .map(|src| {
                    src.windows
                        .iter()
                        .filter(|w| {
                            w.role == WindowRole::Independent
                                && !w.transient_popup
                                && !w.floating_overlay
                                && (w.visible || w.minimized)
                        })
                        .map(|w| w.window_id)
                        .collect()
                })
                .unwrap_or_default();
            observed
                .desktop_saved_windows
                .retain(|saved| live_windows.contains(&saved.window_id));
            let already_mapped: std::collections::BTreeSet<u64> = observed
                .attachments
                .iter()
                .filter(|a| a.connection_id == connection)
                .filter_map(|a| a.target.window_id())
                .collect();
            if !already_mapped.is_empty() {
                return Ok(None);
            }
            // Skip locally-minimized HWNDs when selecting the primary window
            // to focus on Desktop exit so `open_target` never waits 12s for a
            // 0x0 iconic viewport or forces an iconic window back onto screen
            // (Decision 1-A); locally-minimized windows rebind via
            // `restore_parked_after_desktop`.
            let primary_index = observed.desktop_saved_windows.iter().position(|saved| {
                !already_mapped.contains(&saved.window_id)
                    && observed
                        .live_positions
                        .get(&saved.window_id)
                        .or(saved.client_placement.as_ref())
                        .is_none_or(|p| !p.minimized)
            });
            if let Some(index) = primary_index {
                let primary = observed.desktop_saved_windows.remove(index);
                let current_topo = crate::window_layout_store::current_topology_key();
                if observed.active_topology != current_topo {
                    observed.active_topology = current_topo.clone();
                    observed.live_positions.clear();
                }
                let resolved = resolve_desktop_exit_placement(&primary, &current_topo);
                if let Some(p) = resolved {
                    observed.live_positions.insert(primary.window_id, p);
                } else {
                    observed.live_positions.remove(&primary.window_id);
                }
                Some(((session, connection), primary.window_id))
            } else {
                None
            }
        };
        let Some((session, primary)) = next else {
            return Ok(None);
        };
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.set_desktop_window_suspend(false);
        }
        self.open_target(operation, session, Target::Window(primary), None)
            .await
            .map(Some)
    }

    pub(crate) async fn restore_parked_after_desktop(&self) {
        let _operation = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.mapping_operation.lock(),
        )
        .await
        {
            Ok(guard) => guard,
            Err(_) => {
                let in_desktop = {
                    let observed = self.observer.observed.lock().unwrap();
                    observed.connection.is_some_and(|(_, conn)| {
                        observed
                            .attachments
                            .iter()
                            .any(|a| a.connection_id == conn && a.target.window_id().is_none())
                    })
                };
                if !in_desktop && let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
                    let _ = client.sweep_desktop_suspended();
                }
                return;
            }
        };
        let plan = {
            let mut observed = self.observer.observed.lock().unwrap();
            let Some((session, connection)) = observed.connection.filter(|_| observed.allowed)
            else {
                observed.desktop_transition_active = false;
                observed.desktop_saved_windows.clear();
                drop(observed);
                if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
                    let _ = client.sweep_desktop_suspended();
                }
                return;
            };
            let in_desktop = observed
                .attachments
                .iter()
                .any(|a| a.connection_id == connection && a.target.window_id().is_none());
            if in_desktop {
                return;
            }
            observed.desktop_transition_active = false;
            if observed.desktop_saved_windows.is_empty() {
                None
            } else {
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
                            .filter(|w| {
                                w.role == WindowRole::Independent
                                    && !w.transient_popup
                                    && !w.floating_overlay
                                    && (w.visible || w.minimized)
                            })
                            .map(|w| w.window_id)
                            .collect()
                    })
                    .unwrap_or_default();
                let current_topo = crate::window_layout_store::current_topology_key();
                if observed.active_topology != current_topo {
                    observed.active_topology = current_topo.clone();
                    observed.live_positions.clear();
                }
                let saved_list = std::mem::take(&mut observed.desktop_saved_windows);
                let mut remaining = Vec::new();
                for saved in saved_list {
                    if !live_windows.contains(&saved.window_id)
                        || already_mapped.contains(&saved.window_id)
                    {
                        continue;
                    }
                    let explicit = resolve_desktop_exit_placement(&saved, &current_topo);
                    if let Some(p) = explicit {
                        observed.live_positions.insert(saved.window_id, p);
                    } else {
                        observed.live_positions.remove(&saved.window_id);
                    }
                    let hint = self.observer.resolve_placement_hint(
                        &mut observed,
                        saved.window_id,
                        explicit,
                        true,
                    );
                    remaining.push((saved.window_id, hint));
                }
                Some(((session, connection), observed.launch.grant, remaining))
            }
        };
        if let Some((session, grant, remaining)) = plan {
            for (window, hint) in remaining {
                if let Some(placement) = hint {
                    let guard = self.runtime.lock().unwrap();
                    if let Some(client) = guard.client.as_ref() {
                        let _ = client.hint_window_placement(window, placement);
                    }
                }
                let _ = self
                    .mapping_step(session, Some(grant), |c, id| {
                        c.reopen_background_window_view(id, session.1, window)
                    })
                    .await;
            }
        }
        // Always sweep any unclaimed frozen HWNDs after Desktop exit / restore
        // finishes so no orphaned suspended window can ever linger.
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.sweep_desktop_suspended();
        }
        let projected = {
            let mut observed = self.observer.observed.lock().unwrap();
            let source = observed.last_source.clone();
            if let Some(src) = &source
                && src.connected
                && src.remote_allowed
                && src.mapped_display.is_none()
            {
                observed.refresh_mapped_snapshots(src);
            }
            source.as_ref().map(|src| {
                self.observer.config.project_state(
                    self.attempt(),
                    src,
                    &observed.enabled_tray_icons,
                    &observed.ignored_auto_map_apps,
                    Some(&observed.presented_attachments),
                    &observed.desktop_saved_windows,
                    observed.session_audio_allowed,
                    observed.session_mic_allowed,
                )
            })
        };
        if let Some(dir) = projected {
            (self.observer.publish)(dir);
        }
    }

    pub(crate) fn has_directory(&self) -> bool {
        self.observer.observed.lock().unwrap().last_source.is_some()
    }

    pub(crate) fn snapshot_mapped_windows(&self) -> Vec<ReconnectWindowSnapshot> {
        self.observer
            .observed
            .lock()
            .unwrap()
            .last_mapped_snapshots
            .clone()
    }

    /// Automatically remaps windows that were open before an unexpected
    /// disconnect, strictly matching live windows of the exact same remote
    /// process instance `(process_id, process_start_time)`. Restarted apps are
    /// intentionally skipped.
    pub(crate) async fn restore_reconnect_windows(&self, snapshots: Vec<ReconnectWindowSnapshot>) {
        if snapshots.is_empty() {
            return;
        }
        let Ok(_operation) = self.mapping_operation.try_lock() else {
            return;
        };
        let plan = {
            let mut observed = self.observer.observed.lock().unwrap();
            let Some((session, connection)) = observed.connection.filter(|_| observed.allowed)
            else {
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
            let Some(live_windows) = observed.last_source.as_ref().map(|s| s.windows.clone())
            else {
                return;
            };
            let current_topo = crate::window_layout_store::current_topology_key();
            if observed.active_topology.is_empty() || observed.active_topology != current_topo {
                observed.active_topology = current_topo.clone();
                observed.live_positions.clear();
            }
            let matched = match_reconnect_windows(&snapshots, &live_windows, &current_topo);
            let mut entries = Vec::new();
            for (window_id, explicit) in matched {
                if already_mapped.contains(&window_id) {
                    continue;
                }
                let hint =
                    self.observer
                        .resolve_placement_hint(&mut observed, window_id, explicit, true);
                if let Some(placement) = hint {
                    // Seed live_positions immediately so a rapid second
                    // disconnect before frame #1 preserves the restored layout.
                    observed.live_positions.insert(window_id, placement);
                }
                entries.push((window_id, hint));
            }
            ((session, connection), observed.launch.grant, entries)
        };
        let (session, grant, entries) = plan;
        for (window, hint) in entries {
            if let Some(placement) = hint {
                let guard = self.runtime.lock().unwrap();
                if let Some(client) = guard.client.as_ref() {
                    let _ = client.hint_window_placement(window, placement);
                }
            }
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
            let already_in_desktop = observed
                .attachments
                .iter()
                .any(|a| a.connection_id == session.1 && a.target.window_id().is_none());
            let restorable_windows: std::collections::BTreeSet<u64> = observed
                .last_source
                .as_ref()
                .map(|src| {
                    src.windows
                        .iter()
                        .filter(|w| {
                            w.role == WindowRole::Independent
                                && !w.transient_popup
                                && !w.floating_overlay
                        })
                        .map(|w| w.window_id)
                        .collect()
                })
                .unwrap_or_default();
            let mut selected_window = None;
            let mut other_windows = Vec::new();
            for a in observed
                .attachments
                .iter()
                .filter(|a| a.connection_id == session.1)
            {
                if let Some(win_id) = a.target.window_id()
                    && (restorable_windows.is_empty() || restorable_windows.contains(&win_id))
                {
                    if Some(a.id) == observed.selected {
                        selected_window = Some(win_id);
                    } else {
                        other_windows.push(win_id);
                    }
                }
            }
            let mut saved_ids = Vec::new();
            if let Some(primary) = selected_window {
                saved_ids.push(primary);
            }
            for win_id in other_windows {
                if !saved_ids.contains(&win_id) {
                    saved_ids.push(win_id);
                }
            }
            if !saved_ids.is_empty() {
                let topo = crate::window_layout_store::current_topology_key();
                observed.desktop_saved_windows = saved_ids
                    .into_iter()
                    .map(|window_id| SavedDesktopWindow {
                        window_id,
                        topology: topo.clone(),
                        client_placement: observed.live_positions.get(&window_id).copied(),
                    })
                    .collect();
            } else if !already_in_desktop {
                observed.desktop_saved_windows.clear();
            }
            observed.desktop_transition_active = true;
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
        struct DesktopTransitionGuard<'a> {
            remote: &'a RemoteSession,
        }

        impl Drop for DesktopTransitionGuard<'_> {
            fn drop(&mut self) {
                {
                    let mut observed = self.remote.observer.observed.lock().unwrap();
                    observed.desktop_transition_active = false;
                }
                if let Some(client) = self.remote.runtime.lock().unwrap().client.as_ref() {
                    let _ = client.set_desktop_window_suspend(false);
                }
            }
        }

        let _transition_guard = DesktopTransitionGuard { remote: self };
        // Freeze detaching ordinary mapped windows in-place on Origin Desktop
        // instead of destroying their HWNDs, D3D11 devices, and taskbar icons.
        if let Some(client) = self.runtime.lock().unwrap().client.as_ref() {
            let _ = client.set_desktop_window_suspend(true);
        }
        let result = async {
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
            // In non-twin-display mode, parked window detachment can settle
            // async native placement restoration for a few milliseconds.
            const DESKTOP_OPEN_CLEANUP_RETRIES: usize = 15;
            const DESKTOP_OPEN_CLEANUP_DELAY: std::time::Duration =
                std::time::Duration::from_millis(35);
            for attempt in 0..=DESKTOP_OPEN_CLEANUP_RETRIES {
                match self
                    .mapping_step(session, Some(grant), |c, id| {
                        c.select(id, session.1, EmbeddedIntent::OpenDisplay(display))
                    })
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(error)
                        if attempt < DESKTOP_OPEN_CLEANUP_RETRIES
                            && is_retryable_desktop_cleanup_error(&error) =>
                    {
                        tokio::time::sleep(DESKTOP_OPEN_CLEANUP_DELAY).await;
                    }
                    Err(error) => return Err(error),
                }
            }
            unreachable!("bounded desktop open retry loop always returns")
        }
        .await;
        drop(_transition_guard);
        result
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

fn is_retryable_desktop_cleanup_error(error: &str) -> bool {
    error.contains("cleanup is pending")
        || error.contains("restoring the source viewport")
        || error.contains("尚未完成上一次窗口操作")
}

/// Preserves the client's original mapped window placement and mode across
/// Full Desktop mode (Decision 1-A), ignoring any moves, resizes, or maximize
/// changes made inside Desktop mode when falling back to placement hints.
fn resolve_desktop_exit_placement(
    saved: &SavedDesktopWindow,
    current_topology: &str,
) -> Option<anyremote_debug_client::MappedWindowPlacement> {
    if !saved.topology.is_empty() && saved.topology != current_topology {
        return None;
    }
    saved.client_placement
}

/// Strictly matches pre-disconnect window snapshots against currently running
/// remote windows of the EXACT same OS process instance `(process_id, process_start_time)`.
/// Restarted applications get a different PID or start time and are never auto-remapped.
pub(crate) fn match_reconnect_windows(
    snapshots: &[ReconnectWindowSnapshot],
    live_windows: &[anyremote_session::WindowInfo],
    current_topology: &str,
) -> Vec<(u64, Option<anyremote_debug_client::MappedWindowPlacement>)> {
    let candidates: Vec<&anyremote_session::WindowInfo> = live_windows
        .iter()
        .filter(|w| {
            w.role == WindowRole::Independent
                && !w.transient_popup
                && !w.floating_overlay
                && (w.visible || w.minimized)
                && w.process_start_time.is_some_and(|t| t != 0)
        })
        .collect();
    let mut claimed = std::collections::BTreeSet::new();
    let mut matched = Vec::new();
    for snap in snapshots {
        if snap.process_start_time == 0 {
            continue;
        }
        let same_instance = |w: &&anyremote_session::WindowInfo| {
            !claimed.contains(&w.window_id)
                && w.process_id == snap.process_id
                && w.process_start_time == Some(snap.process_start_time)
        };
        let picked = candidates
            .iter()
            .copied()
            .find(|w| same_instance(w) && !snap.title.is_empty() && w.title == snap.title)
            .or_else(|| {
                candidates.iter().copied().find(|w| {
                    same_instance(w)
                        && snap.app_group_id.is_some()
                        && w.app_group_id == snap.app_group_id
                })
            })
            .or_else(|| candidates.iter().copied().find(same_instance));
        if let Some(win) = picked {
            claimed.insert(win.window_id);
            let placement = if snap.topology.is_empty()
                || current_topology.is_empty()
                || snap.topology == current_topology
            {
                snap.placement
            } else {
                // Display topology changed while disconnected (e.g. VR glasses
                // unplugged): drop the old topology's explicit placement so
                // `resolve_placement_hint` restores this topology's saved layout.
                None
            };
            matched.push((win.window_id, placement));
        }
    }
    matched
}

/// Derives the window's aspect ratio from its geometry only when it is not
/// minimized. Minimized Windows HWNDs report the off-screen iconic bar rect
/// (`160x28` at `-32000,-32000`), which would squash taskbar placeholders into
/// a thin horizontal strip.
fn window_aspect_size(
    minimized: bool,
    mode: Option<anyremote_session::WindowMode>,
    rect: [i32; 4],
) -> Option<(u32, u32)> {
    if minimized || mode == Some(anyremote_session::WindowMode::Minimized) {
        return None;
    }
    let [left, top, right, bottom] = rect;
    u32::try_from(right.saturating_sub(left))
        .ok()
        .zip(u32::try_from(bottom.saturating_sub(top)).ok())
        .filter(|&(w, h)| w > 0 && h > 0)
}

#[cfg(test)]
pub(crate) mod tests;
