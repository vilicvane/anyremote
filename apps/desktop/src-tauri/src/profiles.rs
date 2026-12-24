//! Local connection profiles. The identity stays in the user's chosen file.

#[cfg(windows)]
mod picker;
#[cfg(test)]
mod tests;

#[cfg(windows)]
pub(crate) use picker::{pick_identity_file, save_pairing_bundle_file};

use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufReader, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Profile {
    pub id: String,
    pub name: String,
    pub address: SocketAddr,
    pub identity_path: PathBuf,
    pub auto_connect: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mapped_tray_icons: Vec<String>,
}

fn normalize_tray_icons(icons: Vec<String>) -> Vec<String> {
    let mut unique = std::collections::BTreeSet::new();
    for icon in icons {
        let trimmed = icon.trim();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            unique.insert(trimmed.to_owned());
        }
    }
    unique.into_iter().collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileDraft {
    pub name: String,
    pub address: String,
    pub identity_path: PathBuf,
    #[serde(default = "auto_connect_default")]
    pub auto_connect: bool,
}

fn auto_connect_default() -> bool {
    true
}

fn validate_identity_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        return Err("请选择本机的 JSON 身份文件。".into());
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

impl ProfileDraft {
    fn normalize(self, id: String) -> Result<Profile, String> {
        let name = self.name.trim().to_owned();
        if !valid_name(&name) {
            return Err("请填写有效的连接名称。".into());
        }
        let address: SocketAddr = self
            .address
            .trim()
            .parse()
            .ok()
            .filter(|address: &SocketAddr| address.port() != 0)
            .ok_or("请输入 IP 地址和非零端口，例如 192.168.1.10:4433。")?;
        validate_identity_path(&self.identity_path)?;
        Ok(Profile {
            id,
            name,
            address,
            identity_path: self.identity_path,
            auto_connect: self.auto_connect,
            mapped_tray_icons: Vec::new(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SavedProfiles {
    profiles: Vec<Profile>,
}

pub(crate) struct ProfileStore {
    config_dir: PathBuf,
    // The single desktop instance shares this store across all Tauri commands.
    // Hold the lock from loading the current file through its atomic replacement.
    transaction: Mutex<()>,
}

impl ProfileStore {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            transaction: Mutex::new(()),
        }
    }

    pub(crate) fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// A missing config represents an empty directory. An unreadable or malformed
    /// file must be reported so a later edit cannot erase existing connections.
    fn read(&self) -> Result<Vec<Profile>, String> {
        let file = match File::open(self.config_dir.join("profiles.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("无法读取连接配置：{error}")),
        };
        let mut saved: SavedProfiles = serde_json::from_reader(BufReader::new(file))
            .map_err(|_| "连接配置格式无效，请检查 profiles.json。")?;
        let mut ids = HashSet::new();
        for profile in &mut saved.profiles {
            let id = Uuid::try_parse(&profile.id)
                .map_err(|_| "连接配置包含无效的标识，请检查 profiles.json。")?;
            if !ids.insert(id)
                || !valid_name(&profile.name)
                || profile.address.port() == 0
                || validate_identity_path(&profile.identity_path).is_err()
            {
                return Err("连接配置包含无效的数据，请检查 profiles.json。".into());
            }
            profile.id = id.to_string();
            profile.mapped_tray_icons =
                normalize_tray_icons(std::mem::take(&mut profile.mapped_tray_icons));
        }
        Ok(saved.profiles)
    }

    fn write(&self, profiles: Vec<Profile>) -> Result<(), String> {
        fn persist(dir: &Path, profiles: Vec<Profile>) -> io::Result<()> {
            fs::create_dir_all(dir)?;
            let target = dir.join("profiles.json");
            let temp = dir.join(format!(".profiles-{}.tmp", Uuid::new_v4()));
            let written = (|| -> io::Result<()> {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp)?;
                serde_json::to_writer_pretty(&mut file, &SavedProfiles { profiles })?;
                file.write_all(b"\n")?;
                file.sync_all()?;
                Ok(())
            })();
            if let Err(error) = written {
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
            let mut last_error = None;
            for attempt in 0..16u32 {
                match fs::rename(&temp, &target) {
                    Ok(()) => return Ok(()),
                    Err(error)
                        if error.kind() == io::ErrorKind::PermissionDenied
                            || matches!(error.raw_os_error(), Some(5 | 32)) =>
                    {
                        last_error = Some(error);
                        if attempt < 15 {
                            std::thread::sleep(Duration::from_millis(
                                10 + u64::from(attempt).min(4) * 5,
                            ));
                        }
                    }
                    Err(error) => {
                        let _ = fs::remove_file(&temp);
                        return Err(error);
                    }
                }
            }
            let _ = fs::remove_file(&temp);
            Err(last_error.unwrap_or_else(|| io::Error::other("rename failed")))
        }
        persist(&self.config_dir, profiles).map_err(|error| format!("无法保存连接配置：{error}"))
    }

    pub(crate) fn list(&self) -> Result<Vec<Profile>, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        self.read()
    }

    pub(crate) fn save(
        &self,
        id: Option<&str>,
        draft: ProfileDraft,
        validate: impl FnOnce(&Profile) -> Result<(), String>,
    ) -> Result<Profile, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let index = id
            .map(|id| {
                profiles
                    .iter()
                    .position(|p| p.id == id)
                    .ok_or("此连接已被移除。")
            })
            .transpose()?;
        let mut profile = draft.normalize(
            id.map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
        )?;
        if let Some(i) = index {
            profile
                .mapped_tray_icons
                .clone_from(&profiles[i].mapped_tray_icons);
        }
        // An unavailable credential can still be renamed or have auto-connect
        // switched off. A newly selected credential must be a real file.
        let same_identity =
            index.is_some_and(|i| profiles[i].identity_path == profile.identity_path);
        if !same_identity && !fs::metadata(&profile.identity_path).is_ok_and(|file| file.is_file())
        {
            return Err("身份文件不可用，请重新选择。".into());
        }
        if profiles.iter().any(|other| {
            other.id != profile.id
                && other.address == profile.address
                && (other.identity_path == profile.identity_path
                    || same_file::is_same_file(&other.identity_path, &profile.identity_path)
                        .unwrap_or(false))
        }) {
            return Err("该地址和身份文件已存在于连接列表中。".into());
        }
        validate(&profile)?;
        match index {
            Some(index) => profiles[index] = profile.clone(),
            None => profiles.push(profile.clone()),
        }
        self.write(profiles)?;
        Ok(profile)
    }

    pub(crate) fn set_mapped_tray_icons(
        &self,
        id: &str,
        icon_ids: Vec<String>,
    ) -> Result<bool, String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let Some(profile) = profiles.iter_mut().find(|p| p.id == id) else {
            return Ok(false);
        };
        let normalized = normalize_tray_icons(icon_ids);
        if profile.mapped_tray_icons == normalized {
            return Ok(true);
        }
        profile.mapped_tray_icons = normalized;
        self.write(profiles)?;
        Ok(true)
    }

    pub(crate) fn remove(&self, id: &str) -> Result<(), String> {
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| "连接配置暂时不可用。")?;
        let mut profiles = self.read()?;
        let index = profiles
            .iter()
            .position(|p| p.id == id)
            .ok_or("此连接已被移除。")?;
        profiles.remove(index);
        self.write(profiles)
    }
}
