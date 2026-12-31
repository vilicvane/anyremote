use super::{Attempt, RemoteSession};
use crate::model::{ApplicationSearch, LaunchEntry, LaunchTarget};
use anyremote_debug_client::{DesktopAction, EmbeddedDirectory};
use anyremote_session::{
    AppState, InputDesktopState, LauncherInfo, WindowRole, WindowsSessionState,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::Duration,
};
use tokio::sync::oneshot;

type Connection = (u64, u64);
type Reply<T> = oneshot::Sender<Result<T, String>>;

/// The connection survives Windows switching away from, then back to, the
/// interactive desktop. A launch waiting on the first grant must stay retired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Grant {
    generation: u64,
    desktop_revision: u64,
}

impl Grant {
    pub(super) fn from_directory(source: &EmbeddedDirectory) -> Self {
        Self {
            generation: source.windows_session.as_ref().map_or(0, |s| s.generation),
            desktop_revision: source.input_desktop.map_or(0, |(rev, _)| rev),
        }
    }

    pub(super) fn scope(self, (session, connection): Connection) -> String {
        format!(
            "launch-scope-{session}-{connection}-{}-{}",
            self.generation, self.desktop_revision
        )
    }
}

struct Launch {
    id: u64,
    app: Option<u64>,
    elevating: bool,
    ready: Reply<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Root {
    minimized: bool,
    background: bool,
    window: u64,
}

#[derive(Default)]
pub(super) struct Observation {
    pub(super) grant: Grant,
    app_search: bool,
    launch_by_path: bool,
    search: Option<(u64, Reply<ApplicationSearch>)>,
    search_results: BTreeSet<String>,
    icon_results: BTreeSet<String>,
    pending: Option<Launch>,
    // Current directory and launch acknowledgements are delivered independently.
    // Retain one mappable root per process-lifetime app from the same connection.
    roots: BTreeMap<u64, Root>,
}

impl Observation {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn accepts_launcher_id(&self, id: &str) -> bool {
        self.search_results.contains(id)
    }

    pub(super) fn accepts_launcher_icon_id(&self, id: &str) -> bool {
        self.search_results.contains(id) || self.icon_results.contains(id)
    }

    pub(super) fn observe(&mut self, source: &EmbeddedDirectory) {
        let grant = Grant::from_directory(source);
        let can_preserve_elevating = source.connected
            && self.grant.generation == grant.generation
            && source
                .windows_session
                .as_ref()
                .is_none_or(|s| s.state == WindowsSessionState::RemoteAllowed)
            && !matches!(
                source.input_desktop,
                Some((
                    _,
                    InputDesktopState::OtherDesktop | InputDesktopState::AuthorityUnavailable
                ))
            )
            && self.pending.as_ref().is_some_and(|launch| launch.elevating);

        if !source.connected || !source.remote_allowed {
            let preserved = can_preserve_elevating
                .then(|| (self.grant.generation, self.pending.take()))
                .and_then(|(generation, pending)| pending.map(|p| (generation, p)));
            self.clear();
            if let Some((generation, pending)) = preserved {
                self.grant = Grant {
                    generation,
                    desktop_revision: grant.desktop_revision,
                };
                self.pending = Some(pending);
            }
            return;
        }
        if self.grant != grant {
            let preserved = can_preserve_elevating
                .then(|| self.pending.take())
                .flatten();
            self.clear();
            self.grant = grant;
            self.pending = preserved;
        }
        self.app_search = source.app_search;
        self.launch_by_path = source.launch_by_path;
        if !self.app_search {
            self.search = None;
            self.search_results.clear();
            self.icon_results.clear();
        }
        self.roots.clear();
        for w in source.windows.iter().filter(|w| {
            w.role == WindowRole::Independent
                && !w.floating_overlay
                && !w.transient_popup
                && (w.visible || w.minimized)
        }) {
            let rank = Root {
                minimized: w.minimized,
                background: !w.foreground,
                window: w.window_id,
            };
            let best = self.roots.entry(w.app_id).or_insert(rank);
            *best = rank.min(*best);
        }
        self.resolve();
    }

    fn resolve(&mut self) {
        if let Some(app) = self
            .pending
            .as_ref()
            .and_then(|launch| launch.app)
            .filter(|app| self.roots.contains_key(app))
            && let Some(launch) = self.pending.take()
        {
            let _ = launch.ready.send(Ok(app));
        }
    }

    pub(super) fn launched(&mut self, id: u64, app: u64, state: AppState) {
        if let Some(launch) = self
            .pending
            .as_mut()
            .filter(|launch| launch.id == id && launch.app.is_none())
        {
            launch.app = Some(app);
            launch.elevating = state == AppState::Starting;
            self.resolve();
        }
    }

    pub(super) fn exited(&mut self, app: u64, exit_code: Option<u32>) {
        self.roots.remove(&app);
        if let Some(launch) = self.pending.take_if(|launch| launch.app == Some(app)) {
            let message = match exit_code {
                // Win32 ERROR_CANCELLED (1223) from an elevating launch waiting on remote UAC.
                Some(1223) if launch.elevating => "远端 UAC 提权已取消。".into(),
                Some(code) => format!("应用在出现可映射窗口前已退出（退出码 {code}）。"),
                None => "应用在出现可映射窗口前已退出。".into(),
            };
            let _ = launch.ready.send(Err(message));
        }
    }

    fn begin_search(&mut self, id: u64, done: Reply<ApplicationSearch>) {
        if let Some((_, old)) = self.search.replace((id, done)) {
            let _ = old.send(Err("搜索内容已变化。".into()));
        }
        self.search_results.clear();
    }

    pub(super) fn searched(
        &mut self,
        attempt: Attempt,
        (session, connection): Connection,
        id: u64,
        results: Vec<LauncherInfo>,
        truncated: bool,
    ) {
        let Some((_, done)) = self.search.take_if(|(pending, _)| *pending == id) else {
            return;
        };
        if done.is_closed() {
            return;
        }
        let applications = results
            .into_iter()
            .map(|launcher| {
                let token = attempt.bind(format_args!(
                    "launch-{session}-{connection}-{}",
                    launcher.id
                ));
                self.icon_results.insert(launcher.id.clone());
                self.search_results.insert(launcher.id);
                LaunchEntry {
                    token,
                    label: launcher.label,
                }
            })
            .collect();
        if done
            .send(Ok(ApplicationSearch {
                applications,
                truncated,
            }))
            .is_err()
        {
            self.search_results.clear();
        }
    }

    pub(super) fn fail(&mut self, id: u64, message: &str) {
        if let Some((_, done)) = self.search.take_if(|(pending, _)| *pending == id) {
            let _ = done.send(Err(message.into()));
        }
        if let Some(launch) = self.pending.take_if(|launch| launch.id == id) {
            let _ = launch.ready.send(Err(message.into()));
        }
    }
}

impl super::Observation {
    fn launch_connection(&self, local: &str) -> Result<Connection, String> {
        self.connection
            .filter(|&connection| self.allowed && local == self.launch.grant.scope(connection))
            .ok_or_else(|| "远端连接或授权已变化。".into())
    }

    fn launch_action(
        &self,
        attempt: Attempt,
        (session, connection): Connection,
        target: LaunchTarget,
    ) -> Result<DesktopAction, String> {
        match target {
            LaunchTarget::Launcher { token } => {
                let id = Attempt::split(&token)
                    .filter(|(a, _)| *a == attempt)
                    .and_then(|(_, local)| {
                        local.strip_prefix(&format!("launch-{session}-{connection}-"))
                    })
                    .filter(|id| self.accepts_launcher(id))
                    .ok_or("该远端的启动项已变化。")?;
                Ok(DesktopAction::Launch(id.to_owned()))
            }
            LaunchTarget::Path { path } if self.launch.launch_by_path => {
                Ok(DesktopAction::LaunchExecutable(path))
            }
            LaunchTarget::Path { .. } => Err("该远端未开放按路径启动。".into()),
        }
    }

    fn next_launch_request(&mut self) -> Result<u64, String> {
        self.next_id = self.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
        Ok(self.next_id)
    }
}

// Tauri may drop a waiter when the page closes. Remove only that request, even
// when the next search has already replaced it or the remote has reconnected.
struct Waiter<'a> {
    state: &'a Mutex<super::Observation>,
    id: u64,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.launch.search.take_if(|(id, _)| *id == self.id);
        state.launch.pending.take_if(|launch| launch.id == self.id);
    }
}

impl RemoteSession {
    pub(crate) async fn search_applications(
        &self,
        local: &str,
        query: String,
    ) -> Result<ApplicationSearch, String> {
        let (id, reply) = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut state = self.observer.observed.lock().unwrap();
            let (_, connection) = state.launch_connection(local)?;
            if !state.launch.app_search {
                return Err("该远端未开放应用搜索。".into());
            }
            let id = state.next_launch_request()?;
            let (done, reply) = oneshot::channel();
            client
                .search_applications(id, connection, query)
                .map_err(|e| e.to_string())?;
            state.launch.begin_search(id, done);
            (id, reply)
        };
        let _waiter = Waiter {
            state: &self.observer.observed,
            id,
        };
        tokio::time::timeout(Duration::from_secs(10), reply)
            .await
            .map_err(|_| "搜索远端应用超时。")?
            .map_err(|_| "远端连接或授权已变化。")?
    }

    pub(crate) async fn launch_application(
        &self,
        local: &str,
        target: LaunchTarget,
    ) -> Result<super::PresentedView, String> {
        let (session, grant, id, reply) = {
            let runtime = self.runtime.lock().unwrap();
            let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
            let mut state = self.observer.observed.lock().unwrap();
            let session = state.launch_connection(local)?;
            let action = state.launch_action(self.attempt(), session, target)?;
            if state.launch.pending.is_some() {
                return Err("正在等待此远端的应用窗口。".into());
            }
            let id = state.next_launch_request()?;
            let (done, reply) = oneshot::channel();
            client
                .desktop_action(id, session.1, action)
                .map_err(|e| e.to_string())?;
            state.launch.pending = Some(Launch {
                id,
                app: None,
                elevating: false,
                ready: done,
            });
            (session, state.launch.grant, id, reply)
        };
        let waiter = Waiter {
            state: &self.observer.observed,
            id,
        };
        // Launching a background executable is valid; wait 20s for ordinary apps,
        // or up to Windows's 120s UAC consent deadline (+ 20s window creation)
        // when the Host reported AppState::Starting for an elevated launch.
        tokio::pin!(reply);
        let app = match tokio::time::timeout(Duration::from_secs(20), &mut reply).await {
            Ok(result) => result.map_err(|_| "远端连接或授权已变化。")??,
            Err(_) => {
                let is_elevating = {
                    let state = waiter.state.lock().unwrap();
                    state.launch.pending.as_ref().is_some_and(|p| p.elevating)
                };
                if is_elevating {
                    match tokio::time::timeout(Duration::from_secs(120), &mut reply).await {
                        Ok(result) => result.map_err(|_| "远端连接或授权已变化。")??,
                        Err(_) => return Err("等待远端 UAC 确认或应用窗口超时。".into()),
                    }
                } else {
                    let state = waiter.state.lock().unwrap();
                    return Err(
                        if state.launch.pending.as_ref().and_then(|p| p.app).is_some() {
                            "应用已启动，尚未出现可映射的窗口。"
                        } else {
                            "尚未收到远端的启动确认，请查看窗口列表。"
                        }
                        .into(),
                    );
                }
            }
        };
        drop(waiter);
        let operation = tokio::time::timeout(
            Duration::from_secs(10),
            self.mapping_operation.clone().lock_owned(),
        )
        .await
        .map_err(|_| "应用已启动，另一个窗口操作尚未结束。")?;
        let (window, open_grant) = {
            let state = self.observer.observed.lock().unwrap();
            if state.connection != Some(session)
                || !state.allowed
                || state.launch.grant.generation != grant.generation
            {
                return Err("远端连接或授权已变化。".into());
            }
            let window = state
                .launch
                .roots
                .get(&app)
                .ok_or("应用已启动，其窗口已关闭。")?
                .window;
            (window, state.launch.grant)
        };
        self.open_target(
            operation,
            session,
            super::Target::Window(window),
            Some(open_grant),
        )
        .await
        .map_err(|error| format!("应用已启动，打开窗口失败：{error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::source;
    use anyremote_session::WindowInfo;
    use tokio::sync::oneshot::error::TryRecvError;

    fn wait_for_launch(state: &mut Observation, id: u64) -> oneshot::Receiver<Result<u64, String>> {
        let (ready, result) = oneshot::channel();
        state.pending = Some(Launch {
            id,
            app: None,
            elevating: false,
            ready,
        });
        result
    }

    #[test]
    fn an_explicit_exit_ends_only_its_acknowledged_launch_before_a_root_arrives() {
        let mut directory = source();
        let mut root = directory.windows[0].clone();
        root.app_id = 18;
        directory.windows.clear();
        let mut state = Observation::default();
        state.observe(&directory);
        let mut first = wait_for_launch(&mut state, 4);
        state.exited(17, Some(0));
        state.launched(4, 18, AppState::Running);
        state.exited(17, Some(7));
        assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
        state.exited(18, Some(23));
        assert_eq!(
            first.try_recv().unwrap().unwrap_err(),
            "应用在出现可映射窗口前已退出（退出码 23）。"
        );
        directory.windows.push(root.clone());
        state.observe(&directory);
        assert!(state.pending.is_none());

        let mut second = wait_for_launch(&mut state, 5);
        state.launched(5, 19, AppState::Running);
        state.exited(19, None);
        assert_eq!(
            second.try_recv().unwrap().unwrap_err(),
            "应用在出现可映射窗口前已退出。"
        );

        let mut third = wait_for_launch(&mut state, 6);
        state.launched(6, 20, AppState::Running);
        root.app_id = 20;
        directory.windows.push(root);
        state.observe(&directory);
        state.exited(20, Some(0));
        assert_eq!(third.try_recv(), Ok(Ok(20)));
        assert!(!state.roots.contains_key(&20));
    }

    #[test]
    fn matches_acknowledged_process_instance_in_either_event_order() {
        let mut directory = source();
        let template = directory.windows[0].clone();
        directory.windows = vec![
            WindowInfo {
                app_id: 8,
                window_id: 12,
                ..template.clone()
            },
            WindowInfo {
                app_id: 8,
                window_id: 11,
                foreground: true,
                ..template.clone()
            },
            WindowInfo {
                app_id: 2,
                window_id: 1,
                foreground: true,
                ..template.clone()
            },
            WindowInfo {
                app_id: 8,
                window_id: 2,
                visible: false,
                ..template.clone()
            },
            WindowInfo {
                app_id: 8,
                window_id: 3,
                minimized: true,
                ..template.clone()
            },
            WindowInfo {
                app_id: 8,
                window_id: 4,
                role: WindowRole::Owned,
                ..template
            },
        ];
        for ack_first in [true, false] {
            let mut state = Observation::default();
            let mut initial = source();
            initial.windows.clear();
            state.observe(&initial);
            let mut result = wait_for_launch(&mut state, 5);
            state.launched(6, 2, AppState::Running);
            if ack_first {
                state.launched(5, 8, AppState::Running);
                assert_eq!(result.try_recv(), Err(TryRecvError::Empty));
                state.observe(&directory);
            } else {
                state.observe(&directory);
                assert_eq!(result.try_recv(), Err(TryRecvError::Empty));
                state.launched(5, 8, AppState::Running);
            }
            assert_eq!(result.try_recv(), Ok(Ok(8)));
            assert_eq!(state.roots[&8].window, 11);
        }
        directory.windows[1].foreground = false;
        directory.windows.reverse();
        let mut state = Observation::default();
        state.observe(&directory);
        assert_eq!(state.roots[&8].window, 11);
        directory.windows.retain(|w| w.minimized);
        directory.windows[0].visible = false;
        let mut minimized = wait_for_launch(&mut state, 6);
        state.observe(&directory);
        state.launched(6, 8, AppState::Running);
        assert_eq!(minimized.try_recv(), Ok(Ok(8)));
        assert_eq!(state.roots[&8].window, 3);
    }

    #[test]
    fn background_launch_never_falls_back_to_an_unrelated_window() {
        let mut state = Observation::default();
        let mut directory = source();
        state.observe(&directory);
        let mut result = wait_for_launch(&mut state, 20);
        state.launched(20, 17, AppState::Running);
        state.observe(&directory);
        assert_eq!(result.try_recv(), Err(TryRecvError::Empty));
        state.fail(19, "older request");
        assert_eq!(result.try_recv(), Err(TryRecvError::Empty));
        directory.remote_allowed = false;
        state.observe(&directory);
        assert_eq!(result.try_recv(), Err(TryRecvError::Closed));
        state.launched(20, 17, AppState::Running);
        assert!(state.roots.is_empty());
        assert!(state.pending.is_none());
        let mut failed = wait_for_launch(&mut state, 21);
        state.fail(21, "denied");
        assert_eq!(failed.try_recv(), Ok(Err("denied".into())));
    }

    #[test]
    fn elevating_launch_survives_uac_desktop_switch_and_formats_uac_cancellation() {
        let mut directory = source();
        let mut elevated_root = directory.windows[0].clone();
        elevated_root.app_id = 42;
        elevated_root.window_id = 99;
        directory.windows.clear();
        directory.input_desktop = Some((3, InputDesktopState::DefaultActive));

        let mut state = Observation::default();
        state.observe(&directory);

        // 1. UAC cancel path: Starting -> Unknown/WinlogonDesktop -> DefaultActive -> Exited(1223)
        let mut cancelled = wait_for_launch(&mut state, 10);
        state.launched(10, 41, AppState::Starting);
        directory.remote_allowed = false;
        directory.input_desktop = Some((4, InputDesktopState::Unknown));
        state.observe(&directory);
        directory.input_desktop = Some((5, InputDesktopState::WinlogonDesktop));
        state.observe(&directory);
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        state.exited(41, Some(1223));
        assert_eq!(
            cancelled.try_recv().unwrap().unwrap_err(),
            "远端 UAC 提权已取消。"
        );

        // 2. UAC approve path: Starting -> WinlogonDesktop -> DefaultActive(6) + WindowOpened
        directory.remote_allowed = true;
        directory.input_desktop = Some((6, InputDesktopState::DefaultActive));
        state.observe(&directory);
        let mut approved = wait_for_launch(&mut state, 11);
        state.launched(11, 42, AppState::Starting);
        directory.remote_allowed = false;
        directory.input_desktop = Some((7, InputDesktopState::WinlogonDesktop));
        state.observe(&directory);
        assert_eq!(approved.try_recv(), Err(TryRecvError::Empty));
        directory.remote_allowed = true;
        directory.input_desktop = Some((8, InputDesktopState::DefaultActive));
        directory.windows.push(elevated_root);
        state.observe(&directory);
        assert_eq!(approved.try_recv(), Ok(Ok(42)));
        assert_eq!(state.grant.desktop_revision, 8);
        assert_eq!(state.roots[&42].window, 99);
    }

    #[test]
    fn floating_overlay_and_transient_popup_do_not_resolve_launch_root() {
        use anyremote_session::{AppState, InputDesktopState};

        let mut state = Observation::default();
        let mut directory = source();
        let template = directory.windows.remove(0);
        directory.input_desktop = Some((1, InputDesktopState::DefaultActive));
        state.observe(&directory);

        let mut reply = wait_for_launch(&mut state, 1);
        state.launched(1, 55, AppState::Running);

        let mut overlay = template.clone();
        overlay.app_id = 55;
        overlay.window_id = 101;
        overlay.floating_overlay = true;
        let mut popup = template.clone();
        popup.app_id = 55;
        popup.window_id = 102;
        popup.transient_popup = true;
        directory.windows.push(overlay);
        directory.windows.push(popup);
        state.observe(&directory);
        assert_eq!(reply.try_recv(), Err(TryRecvError::Empty));
        assert!(!state.roots.contains_key(&55));

        let mut normal = template;
        normal.app_id = 55;
        normal.window_id = 103;
        directory.windows.push(normal);
        state.observe(&directory);
        assert_eq!(reply.try_recv(), Ok(Ok(55)));
        assert_eq!(state.roots[&55].window, 103);
    }

    #[test]
    fn observer_retires_search_launch_and_mapping_replies_at_a_new_desktop_grant() {
        use crate::remote::{PendingMapping, RemoteConfig};
        use anyremote_debug_client::EmbeddedEvent;
        use anyremote_session::{AppInfo, AppState, InputDesktopState};
        let remote = RemoteSession::new(
            RemoteConfig::profile(
                "work".into(),
                "Work".into(),
                ([127, 0, 0, 1], 4713).into(),
                "test.json".into(),
            ),
            Attempt(4),
            None,
            |_| {},
            |_, _| {},
            |_| {},
        );
        let publish = |desktop_revision| {
            let mut directory = source();
            directory.app_search = true;
            directory.input_desktop = Some((desktop_revision, InputDesktopState::DefaultActive));
            remote
                .observer
                .event(EmbeddedEvent::Directory(Box::new(directory)));
        };
        let app = AppInfo {
            app_id: u64::MAX - 1,
            launcher_id: None,
            state: AppState::Running,
            label: "Work".into(),
            process_id: None,
        };
        publish(3);
        let (search_done, mut search_reply) = oneshot::channel();
        let (mapping_done, mut mapping_reply) = oneshot::channel();
        let (scope, mut launch_reply) = {
            let mut state = remote.observer.observed.lock().unwrap();
            let grant = state.launch.grant;
            state.pending = Some(PendingMapping {
                id: 6,
                grant: Some(grant),
                done: mapping_done,
            });
            state.launch.begin_search(5, search_done);
            (
                grant.scope(state.connection.unwrap()),
                wait_for_launch(&mut state.launch, 4),
            )
        };
        remote.observer.event(EmbeddedEvent::AppLaunched {
            id: 4,
            connection_id: 40,
            app: app.clone(),
        });
        assert_eq!(launch_reply.try_recv(), Err(TryRecvError::Empty));
        publish(4);
        assert!(matches!(search_reply.try_recv(), Err(TryRecvError::Closed)));
        assert_eq!(launch_reply.try_recv(), Err(TryRecvError::Closed));
        assert!(mapping_reply.try_recv().unwrap().is_err());
        remote.observer.event(EmbeddedEvent::Reply {
            id: 6,
            result: Ok(()),
        });
        remote
            .observer
            .event(EmbeddedEvent::ApplicationSearchResults {
                id: 5,
                connection_id: 21,
                applications: vec![LauncherInfo {
                    id: "late".into(),
                    label: "Work".into(),
                }],
                truncated: false,
            });
        let mut fresh = {
            let mut state = remote.observer.observed.lock().unwrap();
            assert!(state.launch_connection(&scope).is_err());
            assert!(!state.accepts_launcher("late"));
            wait_for_launch(&mut state.launch, 7)
        };
        remote.observer.event(EmbeddedEvent::AppLaunched {
            id: 4,
            connection_id: 21,
            app: app.clone(),
        });
        assert_eq!(fresh.try_recv(), Err(TryRecvError::Empty));
        remote.observer.event(EmbeddedEvent::AppLaunched {
            id: 7,
            connection_id: 21,
            app,
        });
        assert_eq!(fresh.try_recv(), Ok(Ok(u64::MAX - 1)));
    }

    #[test]
    fn search_grants_only_latest_returned_ids_in_the_current_scope() {
        let mut state = crate::remote::Observation {
            connection: Some((7, 21)),
            allowed: true,
            ..Default::default()
        };
        let attempt = Attempt(3);
        let session = (7, 21);
        assert!(
            state
                .launch_connection(&Grant::default().scope((8, 21)))
                .is_err()
        );
        let (first, mut replaced) = oneshot::channel();
        state.launch.begin_search(1, first);
        let (latest, mut result) = oneshot::channel();
        state.launch.begin_search(2, latest);
        assert!(replaced.try_recv().unwrap().is_err());
        let application = |id: &str| LauncherInfo {
            id: id.into(),
            label: "App".into(),
        };
        state
            .launch
            .searched(attempt, session, 1, vec![application("old")], false);
        assert!(!state.launch.accepts_launcher_id("old"));
        state
            .launch
            .searched(attempt, session, 2, vec![application("current")], true);
        let found = result.try_recv().unwrap().unwrap();
        assert!(found.truncated);
        let token = &found.applications[0].token;
        assert_eq!(token, "r3-launch-7-21-current");
        let target = |token: &str| LaunchTarget::Launcher {
            token: token.into(),
        };
        assert!(
            matches!(state.launch_action(attempt, session, target(token)), Ok(DesktopAction::Launch(id)) if id == "current")
        );
        for invalid in [
            "r4-launch-7-21-current",
            "r3-launch-7-23-current",
            "r3-launch-7-21-old",
        ] {
            assert!(
                state
                    .launch_action(attempt, session, target(invalid))
                    .is_err()
            );
        }
        let (pending, _result) = oneshot::channel();
        state.launch.begin_search(3, pending);
        // Read-only launcher icon fetches from the previous keystroke remain valid
        // within the same Grant while launch execution requires the latest search.
        assert!(state.launch.accepts_launcher_icon_id("current"));
        assert!(
            state
                .launch_action(attempt, session, target(token))
                .is_err()
        );
        state.launch.clear();
        assert!(!state.launch.accepts_launcher_icon_id("current"));
        state
            .launch
            .searched(attempt, session, 3, vec![application("late")], false);
        assert!(!state.launch.accepts_launcher_id("late"));
        assert!(
            state
                .launch_action(
                    attempt,
                    session,
                    LaunchTarget::Path {
                        path: "program".into()
                    }
                )
                .is_err()
        );
    }
}
