use super::{Attempt, RemoteSession, app_id};
use crate::model::{LaunchEntry, RemoteCommands};
use anyremote_debug_client::{DesktopAction, EmbeddedDirectory};
use anyremote_session::{AppState, InputDesktopState, WindowsSessionReason, WindowsSessionState};
use sha2::{Digest, Sha256};

// Valid host launcher IDs may contain uppercase, dots and underscores. Renderer
// tokens use only lowercase ASCII and hyphens, while the command keeps the exact ID.
pub(super) fn launcher_key(id: &str) -> String {
    format!("{:x}", Sha256::digest(id.as_bytes()))
}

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
        launchers: source
            .launchers
            .iter()
            .map(|l| LaunchEntry {
                token: attempt.bind(format_args!(
                    "launch-{session}-{connection}-{}",
                    launcher_key(&l.id)
                )),
                label: l.label.clone(),
            })
            .collect(),
        close_apps: source
            .apps
            .iter()
            .filter(|a| a.launcher_id.is_some() && a.state != AppState::CloseRequested)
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
        Some((WindowsSessionState::Returning, _)) => "正在将控制权交还给远端电脑。",
        Some((_, Some(SecureDesktop))) => "远端正在显示受保护的系统界面，映射已暂停。",
        Some((_, Some(Locked))) => "远端 Windows 会话已锁定。",
        Some((_, Some(LocalTakeover | ExplicitReturn))) => "远端电脑正在本地使用此会话。",
        Some((_, Some(Logoff | Disconnected))) => "远端 Windows 会话已结束或断开。",
        _ => "等待 Windows 会话允许远程访问。",
    }
}

impl RemoteSession {
    pub(crate) async fn run_command(&self, token: &str) -> Result<(), String> {
        let (kind, _) = token.split_once('-').ok_or("无效的操作标识。")?;
        let session = self
            .observer
            .observed
            .lock()
            .unwrap()
            .connection
            .ok_or("Windows Remote 未连接。")?;
        let value = token
            .strip_prefix(&format!("{kind}-{}-{}-", session.0, session.1))
            .filter(|v| !v.is_empty())
            .ok_or("远端会话已变化。")?;
        let action = match kind {
            "launch" => DesktopAction::Launch(
                self.observer
                    .observed
                    .lock()
                    .unwrap()
                    .launchers
                    .get(value)
                    .ok_or("启动项已不可用。")?
                    .clone(),
            ),
            "close" => DesktopAction::CloseApp(value.parse().map_err(|_| "应用标识无效。")?),
            "return" => DesktopAction::ReturnLocal(value.parse().map_err(|_| "会话版本无效。")?),
            _ => return Err("未知的远端操作。".into()),
        };
        self.mapping_step(session, |c, id| c.desktop_action(id, session.1, action))
            .await
    }
}
