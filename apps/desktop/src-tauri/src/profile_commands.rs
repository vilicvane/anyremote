//! The launcher owns profile management. Serialize changes to the saved settings
//! and the live host registry so a concurrent connect cannot use an old address.
use crate::{
    host::{Host, authorize},
    profiles::{Profile, ProfileDraft, ProfileStore},
    remote::RemoteConfig,
};
use std::{path::PathBuf, sync::Mutex};
use tauri::{AppHandle, Manager, State, WebviewWindow};

pub(crate) struct Profiles {
    store: ProfileStore,
    changes: Mutex<()>,
}

fn config(profile: &Profile) -> RemoteConfig {
    RemoteConfig::profile(
        profile.id.clone(),
        profile.name.clone(),
        profile.address,
        profile.identity_path.clone(),
    )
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

    fn changing(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        self.changes
            .lock()
            .map_err(|_| "远端配置暂时不可用。".into())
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
    draft: ProfileDraft,
) -> Result<Profile, String> {
    authorize(&view, None)?;
    let _change = profiles.changing()?;
    let profile = profiles.store.save(id.as_deref(), draft, |profile| {
        host.check_remote_update(&config(profile))
    })?;
    host.install_remote(view.app_handle(), config(&profile), false)?;
    Ok(profile)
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
