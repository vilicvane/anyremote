//! Optional startup snapshot of classic installed executable launchers.
//! Discovery is not APP ownership: a single-instance application may hand off
//! outside its newly launched job, which cannot authorize that existing process.
use super::{Launcher, LauncherTarget};
use anyhow::{Context, Result};
use anyremote_session::LauncherInfo;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

mod apps_folder;
mod environment;
mod local;
mod registry;
mod shortcuts;
mod watch;

pub(in crate::applications) use watch::InstalledInventory;

const MAX_ENTRIES: usize = 512;
const MAX_WORK: usize = 8192;
const MAX_RESULTS: usize = 32;
const SCAN_BUDGET: Duration = Duration::from_secs(5);

pub(super) struct Installed {
    entries: BTreeMap<String, Launcher>,
    index: Vec<SearchEntry>,
    incomplete: bool,
}
struct SearchEntry {
    id: String,
    label: String,
    label_len: usize,
    tokens: Vec<String>,
    secondary: String,
    app_path_only: bool,
}

impl Installed {
    fn new(
        entries: BTreeMap<String, Launcher>,
        aliases: BTreeMap<String, Vec<String>>,
        app_path_only: HashSet<String>,
        incomplete: bool,
    ) -> Self {
        let mut index: Vec<_> = entries
            .values()
            .map(|entry| {
                let label = entry.label.to_lowercase();
                let label_len = label.chars().count();
                let tokens = match &entry.target {
                    LauncherTarget::Executable { executable, .. } => {
                        let mut list = Vec::new();
                        if let Some(name) = executable
                            .file_name()
                            .map(|s| s.to_string_lossy().to_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            if let Some(stem) = strip_exe_suffix(&name)
                                && !stem.is_empty()
                            {
                                list.push(stem.to_owned());
                            }
                            list.push(name);
                        }
                        let path_key = executable.to_string_lossy().to_lowercase();
                        if let Some(extra) = aliases.get(&path_key) {
                            for alias in extra {
                                if !list.contains(alias) {
                                    list.push(alias.clone());
                                }
                            }
                        }
                        list
                    }
                    LauncherTarget::AppUserModelId(aumid) => aumid_tokens(aumid),
                };
                let secondary = tokens.join(" ");
                SearchEntry {
                    id: entry.id.clone(),
                    label,
                    label_len,
                    tokens,
                    secondary,
                    app_path_only: app_path_only.contains(&entry.id),
                }
            })
            .collect();
        index.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
        Self {
            entries,
            index,
            incomplete,
        }
    }
    /// Call when the host explicitly enables application search (initial scan
    /// and event-driven hot-refreshes). A dedicated apartment performs local
    /// metadata work; enumeration/count/time bounds and cancellation stop
    /// admitting further work cleanly.
    pub(super) fn discover<'a>(configured_ids: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let reserved: HashSet<String> = configured_ids.into_iter().map(str::to_owned).collect();
        Self::discover_cancellable(reserved, Arc::new(AtomicBool::new(false)))?
            .context("initial installed application discovery unexpectedly cancelled")
    }

    pub(super) fn discover_cancellable(
        reserved: HashSet<String>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Option<Self>> {
        let scan_cancel = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("installed-applications".into())
            .spawn(move || {
                let mut scan = Scan::new_with_cancel(reserved, Some(scan_cancel));
                shortcuts::discover(&mut scan);
                if !scan.cancelled() {
                    registry::discover(&mut scan);
                }
                if !scan.cancelled() {
                    apps_folder::discover(&mut scan);
                }
                if scan.cancelled() {
                    None
                } else {
                    Some(scan.finish())
                }
            })?
            .join()
            .map_err(|_| anyhow::anyhow!("installed application discovery panicked"))
            .context("discover installed applications")
    }

    /// `true` means the startup scan or this result set was truncated/unreadable.
    /// Unsupported link types are deliberately outside the supported directory.
    /// Invalid queries produce no matches without changing the fixed snapshot.
    pub(super) fn search(&self, query: &str) -> (Vec<LauncherInfo>, bool) {
        if query.len() > 128 || query.contains('\0') {
            return (Vec::new(), self.incomplete);
        }
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            let matches: Vec<_> = self
                .index
                .iter()
                .take(MAX_RESULTS)
                .filter_map(|entry| self.entries.get(&entry.id).map(Launcher::info))
                .collect();
            let incomplete = self.incomplete || self.index.len() > MAX_RESULTS;
            return (matches, incomplete);
        }

        let mut ranked: Vec<_> = self
            .index
            .iter()
            .filter_map(|entry| search_rank(entry, &query).map(|rank| (rank, entry)))
            .collect();
        ranked.sort_by(|(rank_a, a), (rank_b, b)| {
            rank_a
                .cmp(rank_b)
                .then_with(|| a.app_path_only.cmp(&b.app_path_only))
                .then_with(|| a.label_len.cmp(&b.label_len))
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.id.cmp(&b.id))
        });
        let incomplete = self.incomplete || ranked.len() > MAX_RESULTS;
        let matches = ranked
            .into_iter()
            .take(MAX_RESULTS)
            .filter_map(|(_, entry)| self.entries.get(&entry.id).map(Launcher::info))
            .collect();
        (matches, incomplete)
    }

    pub(super) fn get(&self, id: &str) -> Option<&Launcher> {
        self.entries.get(id)
    }
}

fn search_rank(entry: &SearchEntry, query: &str) -> Option<u8> {
    if entry.label == query {
        return Some(0);
    }
    if entry.tokens.iter().any(|token| token == query) {
        return Some(1);
    }
    if entry.label.starts_with(query) {
        return Some(2);
    }
    if has_word_prefix(&entry.label, query) {
        return Some(3);
    }
    if entry.tokens.iter().any(|token| token.starts_with(query)) {
        return Some(4);
    }
    if entry.label.contains(query) {
        return Some(5);
    }
    if entry.secondary.contains(query) {
        return Some(6);
    }
    None
}

fn has_word_prefix(text: &str, query: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || matches!(c, '-' | '_' | '.' | '(' | ')' | '/'))
        .filter(|word| !word.is_empty())
        .skip(1)
        .any(|word| word.starts_with(query))
}

fn aumid_tokens(aumid: &str) -> Vec<String> {
    let lower = aumid.to_lowercase();
    let mut tokens = Vec::new();
    let mut push = |value: &str| {
        if !value.is_empty()
            && !matches!(value, "microsoft" | "microsoftwindows" | "windows" | "app")
        {
            let owned = value.to_owned();
            if !tokens.contains(&owned) {
                tokens.push(owned);
            }
        }
    };

    let (family, app_part) = lower.split_once('!').unwrap_or((&lower, ""));
    let package_name = family
        .rsplit_once('_')
        .filter(|(_, hash)| hash.len() == 13 && hash.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|(name, _)| name)
        .unwrap_or(family);

    for segment in package_name.split('.') {
        push(segment);
    }
    for segment in app_part.split('.') {
        push(segment);
    }

    if lower.contains("windowsterminal_") {
        for alias in ["wt", "wt.exe", "terminal"] {
            push(alias);
        }
    } else if lower.contains("windowsnotepad_") {
        for alias in ["notepad", "notepad.exe"] {
            push(alias);
        }
    } else if lower.contains("windowscalculator_") {
        for alias in ["calc", "calc.exe", "calculator"] {
            push(alias);
        }
    } else if lower.contains("microsoft.paint_") {
        for alias in ["mspaint", "mspaint.exe", "paint"] {
            push(alias);
        }
    } else if lower.contains("screensketch_") {
        for alias in ["snipping", "snippingtool"] {
            push(alias);
        }
    } else if lower.contains("immersivecontrolpanel_") {
        for alias in ["settings", "ms-settings"] {
            push(alias);
        }
    }

    tokens
}

struct Scan {
    entries: BTreeMap<String, Launcher>,
    reserved: HashSet<String>,
    targets: HashSet<(String, Option<String>)>,
    executables: HashSet<String>,
    aliases: BTreeMap<String, Vec<String>>,
    app_path_only: HashSet<String>,
    packaged_targets: HashSet<String>,
    remaining: usize,
    deadline: Instant,
    incomplete: bool,
    cancel: Option<Arc<AtomicBool>>,
}
impl Scan {
    #[cfg(test)]
    fn new(reserved: HashSet<String>) -> Self {
        Self::new_with_cancel(reserved, None)
    }

    fn new_with_cancel(reserved: HashSet<String>, cancel: Option<Arc<AtomicBool>>) -> Self {
        Self {
            entries: BTreeMap::new(),
            reserved,
            targets: HashSet::new(),
            executables: HashSet::new(),
            aliases: BTreeMap::new(),
            app_path_only: HashSet::new(),
            packaged_targets: HashSet::new(),
            remaining: MAX_WORK,
            deadline: Instant::now() + SCAN_BUDGET,
            incomplete: false,
            cancel,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn step(&mut self) -> bool {
        if self.cancelled() {
            return false;
        }
        if self.remaining == 0
            || self.entries.len() >= MAX_ENTRIES
            || Instant::now() >= self.deadline
        {
            self.incomplete = true;
            return false;
        }
        self.remaining -= 1;
        true
    }
    fn add(
        &mut self,
        source: &str,
        label: String,
        executable: PathBuf,
        directory: Option<PathBuf>,
    ) {
        if label.is_empty() || label.len() > 1024 || label.contains('\0') {
            return;
        }
        let Some(executable) = local::canonical(&executable, false) else {
            return;
        };
        let directory = match directory {
            Some(path) => match local::canonical(&path, true) {
                Some(path) => Some(path),
                None => return,
            },
            None => None,
        };
        let path_key = executable.to_string_lossy().to_lowercase();
        let effective_directory_key = directory
            .as_deref()
            .or_else(|| executable.parent())
            .map(|p| p.to_string_lossy().to_lowercase());
        let id = identifier(source, &path_key);
        // Never advertise an installed record under a configured ID, even when
        // the configured record points elsewhere. Launch lookup keeps priority.
        if self.reserved.contains(&id)
            || self.entries.contains_key(&id)
            || self
                .targets
                .contains(&(path_key.clone(), effective_directory_key.clone()))
        {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.incomplete = true;
            return;
        }
        let launcher = Launcher::executable(id.clone(), label, executable, Vec::new(), directory);
        if launcher.validate().is_err() {
            return;
        }
        self.targets
            .insert((path_key.clone(), effective_directory_key));
        self.executables.insert(path_key);
        self.entries.insert(id, launcher);
    }

    fn add_app_path(&mut self, source: &str, key_name: &str, executable: PathBuf) {
        let Some(stem) = strip_exe_suffix(key_name) else {
            return;
        };
        if stem.is_empty() || key_name.len() > 256 || key_name.contains('\0') {
            return;
        }
        let Some(executable) = local::canonical(&executable, false) else {
            return;
        };
        if is_packaged_windows_apps_path(&executable) {
            return;
        }

        let path_key = executable.to_string_lossy().to_lowercase();
        let lower_key = key_name.to_lowercase();
        let lower_stem = stem.to_lowercase();
        let bucket = self.aliases.entry(path_key.clone()).or_default();
        for token in [lower_key, lower_stem] {
            if bucket.len() < 16 && !bucket.contains(&token) {
                bucket.push(token);
            }
        }

        // Start Menu shortcuts run before App Paths and carry the canonical
        // user-facing name and working directory; avoid adding a duplicate entry
        // for an executable that is already discoverable.
        if self.executables.contains(&path_key) {
            return;
        }

        let label = crate::app_identity::version_description(&executable)
            .unwrap_or_else(|| stem.to_owned());
        let id = identifier(source, &path_key);
        self.add(source, label, executable, None);
        if self.entries.contains_key(&id) {
            self.app_path_only.insert(id);
        }
    }

    fn add_packaged(&mut self, source: &str, label: String, aumid: String) {
        if label.is_empty() || label.len() > 1024 || label.contains('\0') {
            return;
        }
        let aumid_key = aumid.to_lowercase();
        let id = identifier(source, &aumid_key);
        if self.reserved.contains(&id)
            || self.entries.contains_key(&id)
            || self.packaged_targets.contains(&aumid_key)
        {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.incomplete = true;
            return;
        }
        let launcher = Launcher::packaged(id.clone(), label, aumid);
        if launcher.validate().is_err() {
            return;
        }
        self.packaged_targets.insert(aumid_key);
        self.entries.insert(id, launcher);
    }

    fn finish(self) -> Installed {
        Installed::new(
            self.entries,
            self.aliases,
            self.app_path_only,
            self.incomplete,
        )
    }
}

fn strip_exe_suffix(name: &str) -> Option<&str> {
    let prefix_len = name.len().checked_sub(4)?;
    name.get(prefix_len..)
        .filter(|ext| ext.eq_ignore_ascii_case(".exe"))?;
    name.get(..prefix_len)
}

fn is_packaged_windows_apps_path(path: &std::path::Path) -> bool {
    // Windows 11 registers HKCU App Paths aliases pointing directly inside
    // `%ProgramFiles%\WindowsApps\<PackageFullName>\...`. Packaged GUI apps are
    // already discovered with localized names, icons, and MSIX activation via
    // `FOLDERID_AppsFolder`.
    let lower = path.to_string_lossy().to_lowercase();
    let Some((_, tail)) = lower.split_once(r"\program files\windowsapps\") else {
        return false;
    };
    let Some((package_folder, _)) = tail.split_once('\\') else {
        return false;
    };
    package_folder
        .rsplit_once('_')
        .is_some_and(|(prefix, publisher)| {
            !prefix.is_empty()
                && publisher.len() == 13
                && publisher.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn identifier(source: &str, path: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(source.as_bytes());
    hash.update([0]);
    hash.update(path.as_bytes());
    format!("installed-{:x}", hash.finalize())
}

#[cfg(test)]
mod tests;
