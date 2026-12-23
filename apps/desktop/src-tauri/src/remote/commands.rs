use super::{Attempt, RemoteSession, app_id};
use crate::model::{LaunchEntry, RemoteCommands};
use anyremote_debug_client::{DesktopAction, EmbeddedDirectory};
use anyremote_session::{AppState, InputDesktopState, WindowsSessionReason, WindowsSessionState};

pub(super) fn project(
    source: &EmbeddedDirectory,
    attempt: Attempt,
    session: u64,
    connection: u64,
) -> RemoteCommands {
    let return_control = source
        .windows_session
        .as_ref()
        .filter(|s| s.state == WindowsSessionState::RemoteAllowed)
        .map(|s| attempt.bind(format_args!("return-{session}-{connection}-{}", s.revision)));
    if !source.remote_allowed {
        return RemoteCommands {
            return_control,
            ..Default::default()
        };
    }
    RemoteCommands {
        launch_scope: Some(
            attempt.bind(super::launch::Grant::from_directory(source).scope((session, connection))),
        ),
        app_search: source.app_search,
        launch_by_path: source.launch_by_path,
        launcher_windows: Default::default(),
        launchers: source
            .launchers
            .iter()
            .map(|l| LaunchEntry {
                token: attempt.bind(format_args!("launch-{session}-{connection}-{}", l.id)),
                label: l.label.clone(),
            })
            .collect(),
        close_apps: source
            .apps
            .iter()
            // ListApps is the Host's managed process catalog. A path launch has no launcher ID.
            .filter(|a| a.state != AppState::CloseRequested)
            .map(|a| {
                (
                    attempt.bind(app_id(session, a.app_id)),
                    attempt.bind(format_args!("close-{session}-{connection}-{}", a.app_id)),
                )
            })
            .collect(),
        return_control,
    }
}

pub(super) fn session_status(source: &EmbeddedDirectory) -> &'static str {
    use WindowsSessionReason::*;
    if source
        .windows_session
        .as_ref()
        .is_some_and(|s| s.state == WindowsSessionState::RemoteAllowed)
    {
        if let Some((revision, InputDesktopState::DefaultActive)) = source.input_desktop
            && source.desktop_ready_revision != Some(revision)
        {
            return "远端正在恢复普通桌面。";
        }
        match source.input_desktop.map(|(_, desktop)| desktop) {
            Some(InputDesktopState::WinlogonDesktop) => {
                return "远端已切换至 Windows 登录桌面，窗口映射已暂停。";
            }
            Some(InputDesktopState::OtherDesktop) => return "远端已切换桌面，窗口映射已暂停。",
            Some(InputDesktopState::Unknown) => return "暂时无法确认远端的活动桌面。",
            None => return "正在确认远端的活动桌面…",
            _ => {}
        }
    }
    match source.windows_session.as_ref().map(|s| (s.state, s.reason)) {
        Some((_, Some(SecureDesktop))) => "远端正在显示受保护的系统界面，映射已暂停。",
        Some((_, Some(Locked))) => "远端 Windows 会话已锁定。",
        Some((_, Some(Logoff | Disconnected))) => "远端 Windows 会话已结束或断开。",
        Some((WindowsSessionState::Returning, Some(LocalTakeover | ExplicitReturn))) => {
            "正在将控制权交还给远端电脑。"
        }
        Some((_, Some(LocalTakeover | ExplicitReturn))) => "远端电脑正在本地使用此会话。",
        _ => "等待 Windows 会话允许远程访问。",
    }
}

fn action(token: &str, session: (u64, u64)) -> Result<DesktopAction, String> {
    let (kind, _) = token.split_once('-').ok_or("无效的操作标识。")?;
    let value = token
        .strip_prefix(&format!("{kind}-{}-{}-", session.0, session.1))
        .filter(|v| !v.is_empty())
        .ok_or("远端会话已变化。")?;
    Ok(match kind {
        "launch" => DesktopAction::Launch(value.into()),
        "close" => DesktopAction::CloseApp(value.parse().map_err(|_| "应用标识无效。")?),
        "return" => DesktopAction::ReturnLocal(value.parse().map_err(|_| "会话版本无效。")?),
        _ => return Err("未知的远端操作。".into()),
    })
}

impl RemoteSession {
    pub(crate) async fn run_command(&self, token: &str) -> Result<(), String> {
        let (session, grant) = {
            let state = self.observer.observed.lock().unwrap();
            (
                state.connection.ok_or("Windows Remote 未连接。")?,
                state.launch.grant,
            )
        };
        let action = action(token, session)?;
        if matches!(action, DesktopAction::Launch(_)) {
            return self
                .launch_application(
                    &grant.scope(session),
                    crate::model::LaunchTarget::Launcher {
                        token: self.attempt().bind(token),
                    },
                )
                .await
                .map(|_| ());
        }
        self.mapping_step(session, None, |c, id| {
            c.desktop_action(id, session.1, action)
        })
        .await
    }
}

#[cfg(test)]
#[test]
fn launch_preserves_the_configured_id_and_requires_the_current_connection() {
    let config = super::RemoteConfig::profile(
        "host".into(),
        "Workstation".into(),
        ([127, 0, 0, 1], 4010).into(),
        "test.json".into(),
    );
    let directory = super::tests::snapshot(&config, Attempt(3));
    let token = &directory.backends[0].commands.launchers[0].token;
    let (attempt, local) = Attempt::split(token).unwrap();
    assert_eq!(attempt, Attempt(3));
    assert!(matches!(action(local, (11, 21)), Ok(DesktopAction::Launch(id)) if id == "Draw_A.v3"));
    assert!(action(local, (11, 22)).is_err());
}
