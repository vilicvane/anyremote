//! Optional startup snapshot of classic installed executable launchers.
//! Discovery is not APP ownership: a single-instance application may hand off
//! outside its newly launched job, which cannot authorize that existing process.
use super::Launcher;
use anyhow::{Context, Result};
use anyremote_session::LauncherInfo;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    time::{Duration, Instant},
};

mod environment;
mod local;
mod registry;
mod shortcuts;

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
    filename: String,
}

impl Installed {
    fn new(entries: BTreeMap<String, Launcher>, incomplete: bool) -> Self {
        let mut index: Vec<_> = entries
            .values()
            .map(|entry| SearchEntry {
                id: entry.id.clone(),
                label: entry.label.to_lowercase(),
                filename: entry
                    .executable
                    .file_name()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default(),
            })
            .collect();
        index.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
        Self {
            entries,
            index,
            incomplete,
        }
    }
    /// Call once only when the host explicitly enables application search.
    /// A dedicated apartment performs local metadata work before serving peers.
    /// Enumeration/count/time bounds stop admitting further work; they cannot
    /// preempt a Windows filesystem or registry call already in progress.
    pub(super) fn discover<'a>(configured_ids: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let reserved: HashSet<String> = configured_ids.into_iter().map(str::to_owned).collect();
        std::thread::Builder::new()
            .name("installed-applications".into())
            .spawn(move || {
                let mut scan = Scan::new(reserved);
                shortcuts::discover(&mut scan);
                registry::discover(&mut scan);
                scan.finish()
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
        let mut matches: Vec<_> = self
            .index
            .iter()
            .filter(|entry| entry.label.contains(&query) || entry.filename.contains(&query))
            .take(MAX_RESULTS + 1)
            .filter_map(|entry| self.entries.get(&entry.id).map(Launcher::info))
            .collect();
        let incomplete = self.incomplete || matches.len() > MAX_RESULTS;
        matches.truncate(MAX_RESULTS);
        (matches, incomplete)
    }

    pub(super) fn get(&self, id: &str) -> Option<&Launcher> {
        self.entries.get(id)
    }
}

struct Scan {
    entries: BTreeMap<String, Launcher>,
    reserved: HashSet<String>,
    targets: HashSet<(String, Option<String>)>,
    remaining: usize,
    deadline: Instant,
    incomplete: bool,
}
impl Scan {
    fn new(reserved: HashSet<String>) -> Self {
        Self {
            entries: BTreeMap::new(),
            reserved,
            targets: HashSet::new(),
            remaining: MAX_WORK,
            deadline: Instant::now() + SCAN_BUDGET,
            incomplete: false,
        }
    }
    fn step(&mut self) -> bool {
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
        let directory_key = directory
            .as_ref()
            .map(|p| p.to_string_lossy().to_lowercase());
        let id = identifier(source, &path_key);
        // Never advertise an installed record under a configured ID, even when
        // the configured record points elsewhere. Launch lookup keeps priority.
        if self.reserved.contains(&id)
            || self.entries.contains_key(&id)
            || self
                .targets
                .contains(&(path_key.clone(), directory_key.clone()))
        {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.incomplete = true;
            return;
        }
        let launcher = Launcher {
            id: id.clone(),
            label,
            executable,
            arguments: Vec::new(),
            directory,
        };
        if launcher.validate().is_err() {
            return;
        }
        self.targets.insert((path_key, directory_key));
        self.entries.insert(id, launcher);
    }
    fn finish(self) -> Installed {
        Installed::new(self.entries, self.incomplete)
    }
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
