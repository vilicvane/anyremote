//! Persistent desktop application preferences (language & autostart) with live
//! propagation across the native Windows shell, debug-client dialogs, and React UI.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::{AppHandle, Emitter, WebviewWindow};

const SETTINGS_FILE: &str = "settings.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LanguagePreference {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en")]
    En,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSettings {
    #[serde(default)]
    language: LanguagePreference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsView {
    pub language: LanguagePreference,
    pub effective_language: &'static str,
    pub autostart: bool,
    pub build_id: &'static str,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettingsUpdate {
    pub language: Option<LanguagePreference>,
    pub autostart: Option<bool>,
}

pub struct AppSettings {
    path: PathBuf,
    stored: Mutex<StoredSettings>,
}

#[cfg(windows)]
fn resolve_locale(pref: LanguagePreference) -> anyremote_debug_client::UiLocale {
    match pref {
        LanguagePreference::System => anyremote_debug_client::detect_system_ui_locale(),
        LanguagePreference::ZhCn => anyremote_debug_client::UiLocale::ZhCn,
        LanguagePreference::En => anyremote_debug_client::UiLocale::En,
    }
}

#[cfg(windows)]
fn locale_tag(locale: anyremote_debug_client::UiLocale) -> &'static str {
    match locale {
        anyremote_debug_client::UiLocale::ZhCn => "zh-CN",
        anyremote_debug_client::UiLocale::En => "en",
    }
}

#[cfg(not(windows))]
fn locale_tag_from_pref(pref: LanguagePreference) -> &'static str {
    match pref {
        LanguagePreference::En => "en",
        LanguagePreference::System | LanguagePreference::ZhCn => "zh-CN",
    }
}

fn read_stored(path: &Path) -> StoredSettings {
    let Ok(bytes) = fs::read(path) else {
        return StoredSettings::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_stored(path: &Path, stored: &StoredSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_vec_pretty(stored).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, body).map_err(|e| e.to_string())?;
    if fs::rename(&temp, path).is_err() {
        fs::copy(&temp, path).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(&temp);
    }
    Ok(())
}

impl AppSettings {
    pub fn load(config_dir: PathBuf) -> Self {
        let path = config_dir.join(SETTINGS_FILE);
        let stored = read_stored(&path);
        #[cfg(windows)]
        anyremote_debug_client::set_ui_locale(resolve_locale(stored.language));
        Self {
            path,
            stored: Mutex::new(stored),
        }
    }

    pub fn view(&self) -> AppSettingsView {
        let language = self
            .stored
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .language;
        #[cfg(windows)]
        let effective_language = locale_tag(resolve_locale(language));
        #[cfg(not(windows))]
        let effective_language = locale_tag_from_pref(language);
        #[cfg(windows)]
        let autostart = crate::local_server::query_user_autostart();
        #[cfg(not(windows))]
        let autostart = false;
        AppSettingsView {
            language,
            effective_language,
            autostart,
            build_id: env!("ANYREMOTE_BUILD_ID"),
        }
    }

    pub fn update(&self, patch: AppSettingsUpdate) -> Result<(AppSettingsView, bool), String> {
        let mut language_changed = false;
        if let Some(language) = patch.language {
            let mut guard = self.stored.lock().unwrap_or_else(|p| p.into_inner());
            if guard.language != language {
                guard.language = language;
                write_stored(&self.path, &guard)?;
                language_changed = true;
            }
            #[cfg(windows)]
            anyremote_debug_client::set_ui_locale(resolve_locale(language));
        }
        #[cfg(windows)]
        if let Some(autostart) = patch.autostart {
            crate::local_server::set_user_autostart(autostart)?;
        }
        Ok((self.view(), language_changed))
    }
}

#[tauri::command]
pub fn get_app_settings(
    view: WebviewWindow,
    settings: tauri::State<'_, AppSettings>,
) -> Result<AppSettingsView, String> {
    crate::host::authorize(&view, None)?;
    Ok(settings.view())
}

#[tauri::command]
pub fn set_app_settings(
    app: AppHandle,
    view: WebviewWindow,
    settings: tauri::State<'_, AppSettings>,
    update: AppSettingsUpdate,
) -> Result<AppSettingsView, String> {
    crate::host::authorize(&view, None)?;
    let (next, language_changed) = settings.update(update)?;
    if language_changed {
        crate::launcher::refresh_tray_menu(&app);
        #[cfg(windows)]
        {
            crate::shell::refresh_jumplists();
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                crate::tray_bridge::reconcile(&handle);
            });
        }
    }
    let _ = app.emit("app-settings-changed", &next);
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_default_to_system() {
        let dir =
            std::env::temp_dir().join(format!("anyremote-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let settings = AppSettings::load(dir.clone());
        assert_eq!(settings.view().language, LanguagePreference::System);

        let (view, changed) = settings
            .update(AppSettingsUpdate {
                language: Some(LanguagePreference::En),
                autostart: None,
            })
            .unwrap();
        assert!(changed);
        assert_eq!(view.language, LanguagePreference::En);
        assert_eq!(view.effective_language, "en");

        let reloaded = AppSettings::load(dir.clone());
        assert_eq!(reloaded.view().language, LanguagePreference::En);
        assert_eq!(reloaded.view().effective_language, "en");

        let (view_zh, changed_zh) = reloaded
            .update(AppSettingsUpdate {
                language: Some(LanguagePreference::ZhCn),
                autostart: None,
            })
            .unwrap();
        assert!(changed_zh);
        assert_eq!(view_zh.effective_language, "zh-CN");
        let _ = fs::remove_dir_all(&dir);
    }
}
