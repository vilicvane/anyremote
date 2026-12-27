//! The launcher owns profile management. Serialize changes to the saved settings
//! and the live host registry so a concurrent connect cannot use an old address.
use crate::{
    host::{Host, authorize},
    profiles::{Profile, ProfileDraft, ProfileStore, RemoteAppearance},
    remote::RemoteConfig,
};
use anyremote_session::{ImportedCredential, pair_online, parse_pairing_uri};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf, sync::Mutex};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use uuid::Uuid;

pub(crate) struct Profiles {
    store: ProfileStore,
    changes: Mutex<()>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairProfileDraft {
    #[serde(default)]
    pub name: String,
    pub pairing_input: String,
    #[serde(default)]
    pub pairing_code: String,
    #[serde(default = "default_auto_connect")]
    pub auto_connect: bool,
    #[serde(default)]
    pub appearance: Option<RemoteAppearance>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PickedRemoteIcon {
    pub path: PathBuf,
    pub preview_url: Option<String>,
}

fn default_auto_connect() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectedCredential {
    pub path: PathBuf,
    pub is_bundle: bool,
    pub suggested_name: Option<String>,
    pub suggested_address: Option<String>,
}

fn config(profile: &Profile) -> RemoteConfig {
    RemoteConfig::profile(
        profile.id.clone(),
        profile.name.clone(),
        profile.address,
        profile.identity_path.clone(),
    )
    .with_appearance(profile.appearance.clone())
    .with_mapped_tray_icons(profile.mapped_tray_icons.clone())
}

fn local_client_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Windows 客户端".to_owned())
}

impl Profiles {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            store: ProfileStore::new(directory),
            changes: Mutex::new(()),
        }
    }

    pub(crate) fn initialize(&self, app: &AppHandle) {
        let host = app.state::<Host>();
        match self.store.list() {
            Ok(profiles) => {
                for profile in profiles {
                    if let Err(error) =
                        host.install_remote(app, config(&profile), profile.auto_connect)
                    {
                        diagnostic!("Cannot initialize remote profile: {error}");
                    }
                }
            }
            Err(error) => diagnostic!("Cannot load remote profiles: {error}"),
        }
        match RemoteConfig::from_env() {
            Ok(Some(config)) => {
                if let Err(error) = host.install_remote(app, config, true) {
                    diagnostic!("Cannot initialize environment connection: {error}");
                }
            }
            Ok(None) => {}
            Err(error) => diagnostic!("Invalid environment connection: {error}"),
        }
    }

    pub(crate) fn set_mapped_tray_icons(
        &self,
        id: &str,
        icon_ids: Vec<String>,
    ) -> Result<(), String> {
        let _change = self.changing()?;
        let _ = self.store.set_mapped_tray_icons(id, icon_ids)?;
        Ok(())
    }

    fn changing(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        self.changes
            .lock()
            .map_err(|_| "远端配置暂时不可用。".into())
    }

    fn store_managed_identity(
        &self,
        identity: &anyremote_session::Identity,
    ) -> Result<PathBuf, String> {
        let dir = self.store.config_dir().join("identities");
        let file = dir.join(format!("{}.json", Uuid::new_v4()));
        identity
            .save_atomic(&file)
            .map_err(|error| format!("无法保存配对身份文件：{error}"))?;
        Ok(file)
    }
}

#[tauri::command]
pub(crate) async fn list_remote_profiles(
    view: WebviewWindow,
    profiles: State<'_, Profiles>,
) -> Result<Vec<Profile>, String> {
    authorize(&view, None)?;
    profiles.store.list()
}

#[tauri::command]
pub(crate) async fn save_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: Option<String>,
    mut draft: ProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    if let Ok(ImportedCredential::Bundle(bundle)) = ImportedCredential::load(&draft.identity_path) {
        if draft.name.trim().is_empty() {
            draft.name = bundle.name;
        }
        if draft.address.trim().is_empty()
            && let Some(first_addr) = bundle.addresses.first()
        {
            draft.address = first_addr.clone();
        }
        draft.identity_path = profiles.store_managed_identity(&bundle.identity)?;
    }
    let profile = profiles.store.save(id.as_deref(), draft, |profile| {
        host.check_remote_update(&config(profile))
    })?;
    host.install_remote(view.app_handle(), config(&profile), false)?;
    Ok(profile)
}

#[tauri::command]
pub(crate) async fn pair_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    draft: PairProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    let input = draft.pairing_input.trim();
    let (address, expected_fp, code, uri_name) = if input
        .to_ascii_lowercase()
        .starts_with("anyremote://pair?")
    {
        let parsed = parse_pairing_uri(input).map_err(|e| e.to_string())?;
        (
            parsed.address,
            parsed.server_fingerprint,
            parsed.code,
            parsed.name,
        )
    } else {
        let address: SocketAddr = input
            .parse()
            .ok()
            .filter(|addr: &SocketAddr| addr.port() != 0)
            .ok_or("请输入有效的连接地址（例如 192.168.1.10:47990）或粘贴 anyremote://pair?... 配对链接。")?;
        let code = if !draft.pairing_code.trim().is_empty() {
            draft.pairing_code.trim().to_owned()
        } else {
            return Err("请输入被控端显示的 12 位一次性配对码。".into());
        };
        (address, None, code, None)
    };

    let paired = pair_online(
        address,
        &code,
        expected_fp.as_deref(),
        &local_client_device_name(),
    )
    .await
    .map_err(|error| format!("{error:#}"))?;

    let _change = profiles.changing()?;
    let identity_path = profiles.store_managed_identity(&paired.identity)?;
    let chosen_name = if !draft.name.trim().is_empty() {
        draft.name.trim().to_owned()
    } else if let Some(name) = uri_name.filter(|s| !s.trim().is_empty()) {
        name
    } else if !paired.server_name.trim().is_empty() {
        paired.server_name
    } else {
        address.to_string()
    };
    let profile = profiles.store.save(
        None,
        ProfileDraft {
            name: chosen_name,
            address: address.to_string(),
            identity_path,
            auto_connect: draft.auto_connect,
            appearance: draft.appearance,
        },
        |profile| host.check_remote_update(&config(profile)),
    )?;
    host.install_remote(view.app_handle(), config(&profile), false)?;
    Ok(profile)
}

#[tauri::command]
pub(crate) async fn inspect_remote_identity(
    view: WebviewWindow,
    path: PathBuf,
) -> Result<InspectedCredential, String> {
    authorize(&view, None)?;
    match ImportedCredential::load(&path) {
        Ok(ImportedCredential::Bundle(bundle)) => Ok(InspectedCredential {
            path,
            is_bundle: true,
            suggested_name: Some(bundle.name),
            suggested_address: bundle.addresses.into_iter().next(),
        }),
        Ok(ImportedCredential::Identity(_)) => Ok(InspectedCredential {
            path,
            is_bundle: false,
            suggested_name: None,
            suggested_address: None,
        }),
        Err(error) => Err(format!("无法读取该文件：{error}")),
    }
}

#[tauri::command]
pub(crate) async fn remove_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    profiles.store.remove(&id)?;
    host.remove_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn connect_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    host.connect_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn disconnect_remote_profile(
    view: WebviewWindow,
    host: State<'_, Host>,
    profiles: State<'_, Profiles>,
    id: String,
) -> Result<(), String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    host.disconnect_remote(view.app_handle(), &id)
}

#[tauri::command]
pub(crate) async fn pick_remote_identity(view: WebviewWindow) -> Result<Option<PathBuf>, String> {
    authorize(&view, None)?;
    crate::profiles::pick_identity_file(view).await
}

#[tauri::command]
pub(crate) async fn pick_remote_icon(
    view: WebviewWindow,
) -> Result<Option<PickedRemoteIcon>, String> {
    authorize(&view, None)?;
    let Some(path) = crate::profiles::pick_icon_file(view).await? else {
        return Ok(None);
    };
    let preview_url = crate::icons::custom_icon_data_url(&path);
    if preview_url.is_none() {
        return Err("无法解析该图片文件，请选择有效的 PNG、ICO、JPG 或 WebP 文件。".into());
    }
    Ok(Some(PickedRemoteIcon { path, preview_url }))
}

#[tauri::command]
pub(crate) async fn preview_remote_icon(
    view: WebviewWindow,
    path: PathBuf,
) -> Result<Option<String>, String> {
    authorize(&view, None)?;
    Ok(crate::icons::custom_icon_data_url(&path))
}
