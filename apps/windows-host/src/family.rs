//! Application membership policy. Native identities and input ownership live in
//! windows-control; a process grant is an explicit debug-host policy, not a
//! claim that arbitrary Windows applications have one process.
use crate::native;
use anyhow::{Context, Result, ensure};
use anyremote_session::{WindowInfo, WindowRole};
use anyremote_windows_control::{DesktopSnapshot, TrackedWindow, WindowSnapshot};
use std::collections::{HashMap, HashSet};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};

const MAX_MEMBERS: usize = 256;
pub(crate) const MAX_SURFACES: usize = 16;

struct Application {
    seeds: HashSet<u64>,
    process: Option<native::ProcessLease>,
    managed: Option<Vec<native::ProcessLease>>,
}

struct Facts {
    id: u64,
    pid: u32,
    parent: Option<u64>,
    menu: bool,
    independent: bool,
}
struct Grant {
    app_id: u64,
    seeds: HashSet<u64>,
    process: Option<u32>,
    managed: Vec<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Relation {
    app_id: u64,
    parent: Option<u64>,
    role: WindowRole,
}

/// Recompute authority from current facts. Prior membership is deliberately
/// absent: an owner change cannot leave a window authorized by its old family.
fn admit(facts: &[Facts], grants: &[Grant]) -> HashMap<u64, Relation> {
    let mut admitted = HashMap::new();
    for fact in facts {
        let grant = grants
            .iter()
            .find(|grant| grant.seeds.contains(&fact.id))
            .or_else(|| {
                grants.iter().find(|grant| {
                    fact.independent
                        && (grant.process == Some(fact.pid) || grant.managed.contains(&fact.pid))
                })
            });
        if let Some(grant) = grant {
            // A specifically selected seed is the explicit root of that grant;
            // its native owner never expands authority to an unselected window.
            admitted.insert(
                fact.id,
                Relation {
                    app_id: grant.app_id,
                    parent: None,
                    role: WindowRole::Independent,
                },
            );
        }
    }
    loop {
        let before = admitted.len();
        for fact in facts {
            if admitted.contains_key(&fact.id) {
                continue;
            }
            let Some(parent) = fact.parent else { continue };
            let Some(owner) = admitted.get(&parent) else {
                continue;
            };
            let same_process = facts
                .iter()
                .any(|candidate| candidate.id == parent && candidate.pid == fact.pid);
            let same_job = grants
                .iter()
                .any(|grant| grant.app_id == owner.app_id && grant.managed.contains(&fact.pid));
            if !same_process && !same_job {
                continue;
            }
            admitted.insert(
                fact.id,
                Relation {
                    app_id: owner.app_id,
                    parent: Some(parent),
                    role: if fact.menu {
                        WindowRole::Menu
                    } else {
                        WindowRole::Owned
                    },
                },
            );
        }
        if admitted.len() == before {
            break;
        }
    }
    admitted
}

#[derive(Clone)]
pub(crate) struct Member {
    pub target: TrackedWindow,
    pub snapshot: WindowSnapshot,
    pub app_id: u64,
    pub parent: Option<u64>,
    pub role: WindowRole,
    pub z_order: u32,
}

impl Member {
    pub fn info(&self) -> Result<WindowInfo> {
        let monitor_dpi = native::monitor_dpi(&self.target)?;
        Ok(WindowInfo {
            window_id: self.target.id().value(),
            app_id: self.app_id,
            parent_window_id: self.parent,
            role: self.role,
            frame: (self.role == WindowRole::Independent)
                .then(|| crate::window_frame::read(&self.target, &self.snapshot, monitor_dpi))
                .flatten(),
            title: native::title(&self.target)?,
            process_id: self.snapshot.pid,
            dpi: self.snapshot.dpi,
            monitor_dpi,
            geometry: crate::window_stream::geometry(
                &self.snapshot,
                [self.snapshot.window.left, self.snapshot.window.top],
            ),
            visible: self.snapshot.visible,
            enabled: self.snapshot.enabled,
            minimized: self.snapshot.minimized,
            mode: (self.role == WindowRole::Independent).then_some(if self.snapshot.minimized {
                anyremote_session::WindowMode::Minimized
            } else if self.snapshot.maximized {
                anyremote_session::WindowMode::Maximized
            } else {
                anyremote_session::WindowMode::Normal
            }),
            foreground: self.snapshot.foreground,
        })
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    applications: HashMap<u64, Application>,
    pub members: HashMap<u64, Member>,
    next_app: u64,
}

pub(crate) struct Changes {
    pub opened: Vec<u64>,
    pub closed: Vec<u64>,
    pub applications_closed: Vec<u64>,
}

impl Catalog {
    pub fn reserve_managed(&mut self) -> Result<u64> {
        self.next_app = self
            .next_app
            .checked_add(1)
            .context("APP identity exhausted")?;
        self.applications.insert(
            self.next_app,
            Application {
                seeds: HashSet::new(),
                process: None,
                managed: Some(Vec::new()),
            },
        );
        Ok(self.next_app)
    }
    pub fn update_managed(
        &mut self,
        id: u64,
        processes: Vec<native::ProcessLease>,
    ) -> Result<bool> {
        let app = self
            .applications
            .get_mut(&id)
            .context("managed APP identity is retired")?;
        ensure!(app.managed.is_some(), "APP is not a managed launch");
        let changed = !app
            .managed
            .as_ref()
            .unwrap()
            .iter()
            .filter(|p| p.alive())
            .map(|p| p.pid())
            .eq(processes.iter().map(|p| p.pid()));
        app.managed = Some(processes);
        Ok(changed)
    }
    pub fn retire_managed(&mut self, id: u64) {
        if self
            .applications
            .get(&id)
            .is_some_and(|a| a.managed.is_some())
        {
            self.applications.remove(&id);
        }
    }
    pub fn authorize(&mut self, target: TrackedWindow, process_windows: bool) -> Result<()> {
        let snapshot = target.snapshot()?;
        if self.members.contains_key(&target.id().value()) {
            return Ok(());
        }
        let existing = self.applications.iter().find_map(|(&id, app)| {
            app.process
                .as_ref()
                .filter(|p| p.pid() == snapshot.pid && p.alive())
                .map(|_| id)
        });
        let app_id = if let Some(id) = existing {
            id
        } else {
            self.next_app = self
                .next_app
                .checked_add(1)
                .context("APP identity exhausted")?;
            let process = process_windows
                .then(|| native::ProcessLease::open(snapshot.pid))
                .transpose()?;
            target.validate()?;
            self.applications.insert(
                self.next_app,
                Application {
                    seeds: HashSet::new(),
                    process,
                    managed: None,
                },
            );
            self.next_app
        };
        self.applications
            .get_mut(&app_id)
            .expect("authorized app")
            .seeds
            .insert(target.id().value());
        self.members.insert(
            target.id().value(),
            Member {
                target,
                snapshot,
                app_id,
                parent: None,
                role: WindowRole::Independent,
                z_order: u32::MAX,
            },
        );
        Ok(())
    }

    pub fn reconcile(&mut self, desktop: DesktopSnapshot) -> Result<Changes> {
        let old: HashSet<_> = self.members.keys().copied().collect();
        let observed: HashSet<_> = desktop
            .windows
            .iter()
            .map(|window| window.target.id().value())
            .collect();
        // Build the next catalog transactionally. A live authorized window that
        // could not be observed must not be mistaken for a closed/reparented one.
        for (&id, member) in &self.members {
            if !observed.contains(&id) {
                match member.target.validate() {
                    Ok(()) => return Err(anyremote_windows_control::Error::StateChanged.into()),
                    Err(
                        anyremote_windows_control::Error::StaleTarget
                        | anyremote_windows_control::Error::Closed,
                    ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let by_handle: HashMap<_, _> = desktop
            .windows
            .iter()
            .map(|window| (window.target.hwnd().0 as usize, window.target.id().value()))
            .collect();
        let mut facts = Vec::new();
        for window in &desktop.windows {
            let id = window.target.id().value();
            let explicit = self
                .applications
                .values()
                .any(|app| app.seeds.contains(&id));
            if !old.contains(&id)
                && !explicit
                && (!window.snapshot.visible
                    || window.snapshot.window.width() == 0
                    || window.snapshot.window.height() == 0)
            {
                continue;
            }
            let menu = window.class_name == "#32768";
            let owner = window.snapshot.owner.or_else(|| {
                menu.then(|| menu_owner(window.snapshot.thread_id))
                    .flatten()
            });
            if old.contains(&id)
                && owner
                    .is_some_and(|owner| desktop.unavailable.iter().any(|gap| gap.hwnd == owner))
            {
                return Err(anyremote_windows_control::Error::StateChanged.into());
            }
            facts.push(Facts {
                id,
                pid: window.snapshot.pid,
                parent: owner.and_then(|owner| by_handle.get(&(owner.0 as usize)).copied()),
                menu,
                independent: !menu
                    && owner.is_none()
                    && window.style.0 & WS_CHILD.0 == 0
                    && window.extended_style.0 & WS_EX_TOOLWINDOW.0 == 0,
            });
        }
        let mut grants: Vec<_> = self
            .applications
            .iter()
            .map(|(&app_id, app)| Grant {
                app_id,
                seeds: app.seeds.clone(),
                process: app
                    .process
                    .as_ref()
                    .filter(|process| process.alive())
                    .map(|process| process.pid()),
                managed: app
                    .managed
                    .iter()
                    .flatten()
                    .filter(|p| p.alive())
                    .map(|p| p.pid())
                    .collect(),
            })
            .collect();
        grants.sort_by_key(|grant| grant.app_id);
        let admitted = admit(&facts, &grants);
        ensure!(
            admitted.len() <= MAX_MEMBERS,
            "authorized APP catalog exceeds {MAX_MEMBERS} windows"
        );
        let mut members = HashMap::new();
        for window in desktop.windows {
            let id = window.target.id().value();
            if let Some(relation) = admitted.get(&id) {
                members.insert(
                    id,
                    Member {
                        target: window.target,
                        snapshot: window.snapshot,
                        app_id: relation.app_id,
                        parent: relation.parent,
                        role: relation.role,
                        z_order: window.z_order,
                    },
                );
            }
        }
        let mut applications_closed: Vec<_> = self
            .applications
            .keys()
            .copied()
            .filter(|id| {
                self.applications[id].managed.is_none()
                    && !members.values().any(|member| member.app_id == *id)
            })
            .collect();
        applications_closed.sort_unstable();
        for id in &applications_closed {
            self.applications.remove(id);
        }
        let mut opened: Vec<_> = members
            .keys()
            .copied()
            .filter(|id| !old.contains(id))
            .collect();
        let mut closed: Vec<_> = old
            .into_iter()
            .filter(|id| !members.contains_key(id))
            .collect();
        opened.sort_unstable();
        closed.sort_unstable();
        self.members = members;
        Ok(Changes {
            opened,
            closed,
            applications_closed,
        })
    }
    pub fn family(&self, root: u64) -> Result<Vec<Member>> {
        ensure!(
            self.members.contains_key(&root),
            "unknown or retired window ID"
        );
        let mut members: Vec<_> = self
            .members
            .iter()
            .filter(|(id, _)| {
                **id == root
                    || descends(**id, root, |id| {
                        self.members.get(&id).and_then(|m| m.parent)
                    })
            })
            .map(|(_, m)| m.clone())
            .collect();
        ensure!(
            members.len() <= 64,
            "window family exceeds input scope capacity"
        );
        ensure!(
            members
                .iter()
                .filter(|m| m.snapshot.visible && !m.snapshot.minimized)
                .count()
                <= MAX_SURFACES,
            "window family exceeds {MAX_SURFACES} visible surfaces"
        );
        members.sort_by_key(|m| m.z_order);
        Ok(members)
    }
}

fn descends(mut window: u64, root: u64, parent: impl Fn(u64) -> Option<u64>) -> bool {
    let mut visited = HashSet::new();
    while visited.insert(window) {
        let Some(next) = parent(window) else {
            return false;
        };
        if next == root {
            return true;
        }
        window = next;
    }
    false
}

fn menu_owner(thread: u32) -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: this is a bounded read of the enumerated menu's UI thread state.
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    (!info.hwndMenuOwner.0.is_null()).then_some(info.hwndMenuOwner)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn family_follows_explicit_owners_without_absorbing_independent_windows() {
        let parent = |id| match id {
            2 => Some(1),
            3 => Some(2),
            8 => Some(9),
            9 => Some(8),
            _ => None,
        };
        assert!(descends(3, 1, parent));
        assert!(!descends(4, 1, parent));
        assert!(!descends(8, 1, parent));
    }

    fn fact(id: u64, parent: Option<u64>) -> Facts {
        Facts {
            id,
            pid: 10,
            parent,
            menu: false,
            independent: parent.is_none(),
        }
    }
    fn grant(app_id: u64, seed: u64, process: bool) -> Grant {
        Grant {
            app_id,
            seeds: HashSet::from([seed]),
            process: process.then_some(10),
            managed: Vec::new(),
        }
    }

    #[test]
    fn changed_owner_reassigns_the_family_and_detaching_revokes_window_only_authority() {
        let grants = [grant(1, 1, false), grant(2, 2, false)];
        let mut facts = [
            fact(1, None),
            fact(2, None),
            fact(3, Some(1)),
            fact(4, Some(3)),
        ];
        let first = admit(&facts, &grants);
        assert_eq!(first[&4].app_id, 1);
        facts[2].parent = Some(2);
        let moved = admit(&facts, &grants);
        assert_eq!(moved[&3].parent, Some(2));
        assert_eq!(moved[&4].app_id, 2);
        facts[2].parent = None;
        facts[2].independent = true;
        let detached = admit(&facts, &grants);
        assert!(!detached.contains_key(&3));
        assert!(!detached.contains_key(&4));
    }

    #[test]
    fn live_process_grant_keeps_other_independent_windows_after_last_seed_closes() {
        let grants = [grant(1, 1, true)];
        let facts = [fact(2, None), fact(3, Some(2))];
        let admitted = admit(&facts, &grants);
        assert_eq!(admitted[&2].app_id, 1);
        assert_eq!(admitted[&2].role, WindowRole::Independent);
        assert_eq!(admitted[&3].parent, Some(2));
        // An exited retained process contributes no PID grant, even if a new
        // process now has the same numeric PID and creates identical windows.
        assert!(admit(&facts, &[grant(1, 1, false)]).is_empty());
    }

    #[test]
    fn cross_process_owner_and_unrooted_cycles_never_inherit_authority() {
        let mut cross_process = fact(2, Some(1));
        cross_process.pid = 20;
        let facts = [
            fact(1, None),
            cross_process,
            fact(3, Some(4)),
            fact(4, Some(3)),
        ];
        let admitted = admit(&facts, &[grant(1, 1, false)]);
        assert_eq!(admitted.len(), 1);
        assert!(admitted.contains_key(&1));
    }

    #[test]
    fn managed_job_admits_child_process_windows_but_never_foreign_owners() {
        let mut child = fact(2, Some(1));
        child.pid = 20;
        let mut foreign = fact(3, Some(1));
        foreign.pid = 30;
        let mut other_root = fact(4, None);
        other_root.pid = 20;
        let facts = [fact(1, None), child, foreign, other_root];
        let mut managed = grant(7, 99, false);
        managed.managed = vec![10, 20];
        let admitted = admit(&facts, &[managed]);
        assert_eq!(admitted[&1].app_id, 7);
        assert_eq!(admitted[&2].parent, Some(1));
        assert_eq!(admitted[&4].role, WindowRole::Independent);
        assert!(!admitted.contains_key(&3));
    }

    #[test]
    fn reused_menu_relation_is_recomputed_from_current_owner() {
        let mut menu = fact(3, Some(1));
        menu.menu = true;
        let mut facts = [fact(1, None), fact(2, None), menu];
        let grants = [grant(1, 1, true)];
        assert_eq!(admit(&facts, &grants)[&3].role, WindowRole::Menu);
        facts[2].parent = Some(2);
        assert_eq!(admit(&facts, &grants)[&3].parent, Some(2));
        facts[2].parent = None;
        assert!(!admit(&facts, &grants).contains_key(&3));
    }
}
