//! Application membership policy. Native identities and input ownership live in
//! windows-control; a process grant is an explicit debug-host policy, not a
//! claim that arbitrary Windows applications have one process.
mod desktop;

use crate::native;
use anyhow::{Context, Result, ensure};
use anyremote_session::{WindowInfo, WindowRole};
use anyremote_windows_control::{DesktopSnapshot, TrackedWindow, WindowSnapshot};
use std::collections::{HashMap, HashSet};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};

pub(crate) const MAX_MEMBERS: usize = 256;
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

fn granted_roots(facts: &[Facts], grants: &[Grant]) -> HashMap<u64, Relation> {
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
    admitted
}

/// Follow only current owner edges. A changed owner cannot retain the old
/// family's input or capture authority.
fn admit_owned(facts: &[Facts], grants: &[Grant], admitted: &mut HashMap<u64, Relation>) {
    let mut children: HashMap<u64, Vec<&Facts>> = HashMap::new();
    let mut pending = Vec::new();
    for fact in facts {
        if let Some(root) = admitted.get(&fact.id) {
            pending.push((fact, root.app_id));
        } else if let Some(parent) = fact.parent {
            children.entry(parent).or_default().push(fact);
        }
    }
    while let Some((parent, app_id)) = pending.pop() {
        for &fact in children.get(&parent.id).into_iter().flatten() {
            let same_process = parent.pid == fact.pid;
            let same_job = grants
                .iter()
                .any(|grant| grant.app_id == app_id && grant.managed.contains(&fact.pid));
            if !same_process && !same_job {
                continue;
            }
            admitted.insert(
                fact.id,
                Relation {
                    app_id,
                    parent: Some(parent.id),
                    role: if fact.menu {
                        WindowRole::Menu
                    } else {
                        WindowRole::Owned
                    },
                },
            );
            pending.push((fact, app_id));
        }
    }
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
            process_start_time: self.target.process_start_time(),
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
    // A desktop-discovered root has a directory identity, never a process
    // grant or a managed Job. Keep its identity across hide/show while the
    // tracker still observes the same lifetime on the authorized desktop.
    desktop_apps: HashMap<u64, u64>,
    pub members: HashMap<u64, Member>,
    next_app: u64,
}

pub(crate) struct Changes {
    pub closed: Vec<u64>,
    pub applications_closed: Vec<u64>,
}

pub(crate) struct Observation {
    members: HashMap<u64, Member>,
    desktop_apps: HashMap<u64, u64>,
    changes: Changes,
}

impl Observation {
    pub fn directory(&self) -> Result<HashMap<u64, WindowInfo>> {
        self.members
            .iter()
            .map(|(&id, m)| Ok((id, m.info()?)))
            .collect()
    }
}

impl Catalog {
    /// True for a published window whose membership came from the desktop
    /// grant, including a popup belonging to a discovered root.
    pub(crate) fn is_desktop_member(&self, window: u64) -> bool {
        self.members
            .get(&window)
            .is_some_and(|member| self.desktop_apps.values().any(|app| *app == member.app_id))
    }

    /// A managed Job can lose a process before the next window directory is
    /// published. Check the grant underlying an already admitted root.
    pub(crate) fn retains_root_grant(
        &self,
        app_id: u64,
        root: &WindowSnapshot,
        desktop_active: bool,
    ) -> bool {
        let window = root.id.value();
        if let Some(app) = self.applications.get(&app_id) {
            return app.seeds.contains(&window)
                || app
                    .process
                    .iter()
                    .chain(app.managed.iter().flatten())
                    .any(|process| process.pid() == root.pid && process.alive());
        }
        desktop_active && self.desktop_apps.get(&window) == Some(&app_id)
    }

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
        if self
            .members
            .get(&target.id().value())
            .is_some_and(|member| self.applications.contains_key(&member.app_id))
        {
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

    pub fn observe(
        &self,
        desktop: DesktopSnapshot,
        desktop_roots: Option<&HashSet<u64>>,
        mapped: &HashSet<u64>,
    ) -> Result<Observation> {
        let old: HashSet<_> = self.members.keys().copied().collect();
        let observed: HashSet<_> = desktop
            .windows
            .iter()
            .map(|window| window.target.id().value())
            .collect();
        let previous_desktop_apps: HashSet<_> = self.desktop_apps.values().copied().collect();
        // Build the next catalog transactionally. A live authorized window that
        // could not be observed must not be mistaken for a closed/reparented one.
        for (&id, member) in &self.members {
            if !observed.contains(&id) && !previous_desktop_apps.contains(&member.app_id) {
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
                && !desktop_roots.is_some_and(|roots| roots.contains(&id))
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
            if self
                .members
                .get(&id)
                .is_some_and(|member| !previous_desktop_apps.contains(&member.app_id))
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
        let mut admitted = granted_roots(&facts, &grants);
        let mut next_app = self.next_app;
        let mut desktop_apps = desktop::applications(
            &self.desktop_apps,
            &observed,
            desktop_roots,
            &mut admitted,
            &mut next_app,
        )?;
        admit_owned(&facts, &grants, &mut admitted);
        // A former desktop root may now belong to another root as a popup.
        desktop_apps.retain(|window, app| admitted.get(window).is_none_or(|r| r.app_id == *app));
        desktop::fit_families(&mut admitted, &desktop_apps, mapped, &old)?;
        // Do not reserve an application identity for a new family which was
        // never published. Hidden, previously admitted roots keep theirs.
        desktop_apps.retain(|window, _| {
            admitted.contains_key(window) || self.desktop_apps.contains_key(window)
        });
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
        applications_closed.extend(
            self.desktop_apps
                .iter()
                .filter_map(|(window, app)| (!desktop_apps.contains_key(window)).then_some(*app)),
        );
        applications_closed.sort_unstable();
        let mut closed: Vec<_> = old
            .into_iter()
            .filter(|id| !members.contains_key(id))
            .collect();
        closed.sort_unstable();
        Ok(Observation {
            members,
            desktop_apps,
            changes: Changes {
                closed,
                applications_closed,
            },
        })
    }

    pub fn apply(&mut self, observation: Observation) -> Changes {
        for id in &observation.changes.applications_closed {
            self.applications.remove(id);
        }
        if let Some(latest) = observation.desktop_apps.values().max() {
            self.next_app = self.next_app.max(*latest);
        }
        self.members = observation.members;
        self.desktop_apps = observation.desktop_apps;
        observation.changes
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
    fn admit(facts: &[Facts], grants: &[Grant]) -> HashMap<u64, Relation> {
        let mut roots = granted_roots(facts, grants);
        admit_owned(facts, grants, &mut roots);
        roots
    }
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
    fn desktop_discovery_adds_only_unclaimed_roots_and_their_current_family() {
        let mut managed = grant(11, 99, false);
        managed.managed = vec![20];
        let mut managed_window = fact(2, None);
        managed_window.pid = 20;
        let mut other_process_popup = fact(5, Some(3));
        other_process_popup.pid = 30;
        let facts = [
            fact(1, None),
            managed_window,
            fact(3, None),
            fact(4, Some(3)),
            other_process_popup,
            fact(6, None),
        ];
        let grants = [grant(10, 1, false), managed];
        let eligible = HashSet::from([1, 2, 3]);
        let mut roots = granted_roots(&facts, &grants);
        let mut next = 11;
        let external = desktop::applications(
            &HashMap::new(),
            &eligible,
            Some(&eligible),
            &mut roots,
            &mut next,
        )
        .unwrap();
        admit_owned(&facts, &grants, &mut roots);
        assert_eq!(external, HashMap::from([(3, 12)]));
        assert_eq!(roots[&1].app_id, 10);
        assert_eq!(roots[&2].app_id, 11);
        assert_eq!(roots[&3].app_id, 12);
        assert_eq!(
            roots[&4],
            Relation {
                app_id: 12,
                parent: Some(3),
                role: WindowRole::Owned
            }
        );
        assert!(!roots.contains_key(&5));
        assert!(!roots.contains_key(&6));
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
