//! Application membership policy. Native identities and input ownership live in
//! windows-control; a process grant is an explicit debug-host policy, not a
//! claim that arbitrary Windows applications have one process.
mod desktop;

use crate::native;
use anyhow::{Context, Result, ensure};
use anyremote_session::{WindowInfo, WindowRole};
use anyremote_windows_control::{DesktopSnapshot, TrackedWindow, WindowSnapshot};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};
use windows::Win32::{
    Foundation::{GetLastError, HWND, SetLastError, WIN32_ERROR},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    UI::WindowsAndMessaging::*,
};

pub(crate) const MAX_MEMBERS: usize = 256;
pub(crate) const MAX_SURFACES: usize = 16;

struct Application {
    seeds: HashSet<u64>,
    /// Explicit seed windows that were already hidden when authorized (e.g.
    /// explicit `--window` fixtures). Any window observed visible retires as
    /// closed once it hides (such as closing to the notification area).
    hidden_seeds: HashSet<u64>,
    process: Option<native::ProcessLease>,
    managed: Option<Vec<native::ProcessLease>>,
    prior_windows: HashSet<u64>,
}

struct Facts {
    id: u64,
    pid: u32,
    hosted_pid: u32,
    parent: Option<u64>,
    menu: bool,
    independent: bool,
}
struct Grant {
    app_id: u64,
    seeds: HashSet<u64>,
    process: Option<u32>,
    managed: Vec<u32>,
    prior_windows: HashSet<u64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Relation {
    app_id: u64,
    parent: Option<u64>,
    role: WindowRole,
}

fn matches_grant_process(grant: &Grant, fact: &Facts) -> bool {
    grant.process == Some(fact.pid)
        || grant.managed.contains(&fact.pid)
        || (fact.hosted_pid != fact.pid && grant.managed.contains(&fact.hosted_pid))
}

fn granted_roots(facts: &[Facts], grants: &[Grant]) -> HashMap<u64, Relation> {
    let mut admitted = HashMap::new();
    for fact in facts {
        let grant = grants
            .iter()
            .rfind(|grant| grant.seeds.contains(&fact.id))
            .or_else(|| {
                if !fact.independent {
                    return None;
                }
                grants
                    .iter()
                    .rfind(|grant| {
                        !grant.prior_windows.contains(&fact.id)
                            && matches_grant_process(grant, fact)
                    })
                    .or_else(|| {
                        grants
                            .iter()
                            .rfind(|grant| matches_grant_process(grant, fact))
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
fn admit_owned(
    facts: &[Facts],
    grants: &[Grant],
    desktop_owned: Option<&HashSet<u64>>,
    admitted: &mut HashMap<u64, Relation>,
) {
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
            let same_process = parent.pid == fact.pid || parent.hosted_pid == fact.pid;
            let same_job = grants
                .iter()
                .any(|grant| grant.app_id == app_id && grant.managed.contains(&fact.pid));
            let same_desktop_login = desktop_owned.is_some_and(|owned| owned.contains(&fact.id));
            if !same_process && !same_job && !same_desktop_login {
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
    pub app_name: Option<String>,
    pub app_group_id: Option<String>,
    pub parent: Option<u64>,
    pub role: WindowRole,
    pub no_activate: bool,
    pub click_through: bool,
    pub transient_popup: bool,
    pub z_order: u32,
}

impl Member {
    pub fn activatable(&self) -> bool {
        self.snapshot.visible
            && self.snapshot.enabled
            && (self.transient_popup || (self.role != WindowRole::Menu && !self.no_activate))
    }

    pub fn info(&self) -> Result<WindowInfo> {
        let monitor_dpi = native::monitor_dpi(&self.target)?;
        let raw_title = native::title(&self.target)?;
        let title = if raw_title.trim().is_empty() && self.role == WindowRole::Independent {
            self.app_name.clone().unwrap_or(raw_title)
        } else {
            raw_title
        };
        let frame = if self.transient_popup {
            Some(anyremote_session::WindowFrame {
                system_caption: false,
                can_minimize: false,
                can_maximize: false,
                can_resize: false,
            })
        } else {
            (self.role == WindowRole::Independent)
                .then(|| crate::window_frame::read(&self.target, &self.snapshot, monitor_dpi))
                .flatten()
        };
        let mode = if self.transient_popup {
            Some(anyremote_session::WindowMode::Normal)
        } else {
            (self.role == WindowRole::Independent).then_some(if self.snapshot.minimized {
                anyremote_session::WindowMode::Minimized
            } else if self.snapshot.maximized {
                anyremote_session::WindowMode::Maximized
            } else {
                anyremote_session::WindowMode::Normal
            })
        };
        Ok(WindowInfo {
            window_id: self.target.id().value(),
            app_id: self.app_id,
            parent_window_id: self.parent,
            role: self.role,
            frame,
            title,
            app_name: self.app_name.clone(),
            app_group_id: self.app_group_id.clone(),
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
            mode,
            foreground: self.snapshot.foreground,
            transient_popup: self.transient_popup,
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
    /// Standalone transient popups (such as notification-area context menus)
    /// explicitly admitted on the authorized desktop until they hide or close.
    transient_popups: HashSet<u64>,
    pub members: HashMap<u64, Member>,
    app_names: RefCell<crate::app_identity::AppNameCache>,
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
    pub(crate) fn admit_transient_popup(&mut self, window_id: u64) {
        self.transient_popups.clear();
        self.transient_popups.insert(window_id);
    }

    pub(crate) fn retire_transient_popup(&mut self, window_id: u64) -> bool {
        self.transient_popups.remove(&window_id)
    }

    pub(crate) fn is_transient_popup(&self, window_id: u64) -> bool {
        self.transient_popups.contains(&window_id)
    }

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
        let hosted_pid = crate::app_identity::hosted_uwp_pid(root.hwnd, root.pid);
        if let Some(app) = self.applications.get(&app_id) {
            return app.seeds.contains(&window)
                || app
                    .process
                    .iter()
                    .chain(app.managed.iter().flatten())
                    .any(|process| {
                        (process.pid() == root.pid || process.pid() == hosted_pid)
                            && process.alive()
                    });
        }
        desktop_active && self.desktop_apps.get(&window) == Some(&app_id)
    }

    pub fn reserve_managed(&mut self) -> Result<u64> {
        self.next_app = self
            .next_app
            .checked_add(1)
            .context("APP identity exhausted")?;
        let prior_windows = self.members.keys().copied().collect();
        self.applications.insert(
            self.next_app,
            Application {
                seeds: HashSet::new(),
                hidden_seeds: HashSet::new(),
                process: None,
                managed: Some(Vec::new()),
                prior_windows,
            },
        );
        Ok(self.next_app)
    }

    /// Adopts an already-authorized desktop window into a pending single-instance
    /// launch identity after its short-lived launcher shim hands off and exits.
    pub fn bind_handoff_seed(&mut self, id: u64, target: &TrackedWindow) -> Result<()> {
        let app = self
            .applications
            .get_mut(&id)
            .context("managed APP identity is retired")?;
        target.validate()?;
        app.seeds.insert(target.id().value());
        // Switch lifetime tracking from the exited launcher shim job to the
        // explicit window seed so Catalog closes the APP once this window closes.
        app.managed = None;
        Ok(())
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
                    hidden_seeds: HashSet::new(),
                    process,
                    managed: None,
                    prior_windows: HashSet::new(),
                },
            );
            self.next_app
        };
        let app = self.applications.get_mut(&app_id).expect("authorized app");
        app.seeds.insert(target.id().value());
        if !snapshot.visible {
            app.hidden_seeds.insert(target.id().value());
        }
        let identity = self
            .app_names
            .borrow_mut()
            .resolve_identity(&target, &snapshot);
        // SAFETY: read-only style query on a tracked handle whose identity is validated below.
        let ex_style = unsafe { GetWindowLongPtrW(target.hwnd(), GWL_EXSTYLE) } as u32;
        let no_activate = (ex_style & WS_EX_NOACTIVATE.0) != 0;
        let click_through = (ex_style & WS_EX_TRANSPARENT.0) != 0;
        target.validate()?;
        self.members.insert(
            target.id().value(),
            Member {
                target,
                snapshot,
                app_id,
                app_name: identity.app_name,
                app_group_id: identity.app_group_id,
                parent: None,
                role: WindowRole::Independent,
                no_activate,
                click_through,
                transient_popup: false,
                z_order: u32::MAX,
            },
        );
        Ok(())
    }

    pub fn observe(
        &self,
        desktop: DesktopSnapshot,
        desktop_grant: Option<&native::desktop_windows::DesktopEligible>,
        mapped: &HashSet<u64>,
    ) -> Result<Observation> {
        let combined_desktop_roots: Option<HashSet<u64>> = desktop_grant.map(|grant| {
            let mut roots = grant.roots.clone();
            for window in &desktop.windows {
                let id = window.target.id().value();
                if self.transient_popups.contains(&id)
                    && window.snapshot.visible
                    && !window.snapshot.minimized
                    && window.snapshot.window.width() > 0
                    && window.snapshot.window.height() > 0
                {
                    roots.insert(id);
                }
            }
            roots
        });
        let desktop_roots = combined_desktop_roots.as_ref();
        let desktop_owned = desktop_grant.map(|grant| &grant.owned);
        let old: HashSet<_> = self.members.keys().copied().collect();
        let observed: HashSet<_> = desktop
            .windows
            .iter()
            .map(|window| window.target.id().value())
            .collect();
        let previous_desktop_apps: HashSet<_> = self.desktop_apps.values().copied().collect();
        // Build the next catalog transactionally. A live authorized top-level
        // window that could not be observed must not be mistaken for a closed
        // one, whereas an HWND genuinely reparented into a child surface is no
        // longer a top-level desktop window and retires cleanly.
        for (&id, member) in &self.members {
            if !observed.contains(&id) && !previous_desktop_apps.contains(&member.app_id) {
                if desktop
                    .unavailable
                    .iter()
                    .any(|gap| gap.hwnd == member.target.hwnd())
                {
                    return Err(anyremote_windows_control::Error::StateChanged.into());
                }

                match member.target.validate() {
                    Ok(()) => {
                        if !is_reparented_child(&member.target)? {
                            return Err(anyremote_windows_control::Error::StateChanged.into());
                        }
                    }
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
        let by_window_hwnd: HashMap<usize, &_> = desktop
            .windows
            .iter()
            .map(|window| (window.target.hwnd().0 as usize, window))
            .collect();
        let mut facts = Vec::new();
        for window in &desktop.windows {
            let id = window.target.id().value();
            let explicit = self
                .applications
                .values()
                .any(|app| app.seeds.contains(&id));
            let allow_hidden_seed = self
                .applications
                .values()
                .any(|app| app.hidden_seeds.contains(&id))
                || self
                    .members
                    .get(&id)
                    .is_some_and(|m| !m.snapshot.visible && !m.snapshot.minimized);
            let hidden = !window.snapshot.visible && !window.snapshot.minimized;
            let empty = !window.snapshot.minimized
                && (window.snapshot.window.width() == 0 || window.snapshot.window.height() == 0);
            if !allow_hidden_seed
                && !desktop_roots.is_some_and(|roots| roots.contains(&id))
                && (hidden || empty)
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
            let hosted_pid = if window.class_name == "ApplicationFrameWindow" {
                crate::app_identity::hosted_uwp_pid(window.target.hwnd(), window.snapshot.pid)
            } else {
                window.snapshot.pid
            };
            let hosted_core_surface = is_hosted_core_window_class(&window.class_name);
            let cloaked_uwp_frame = !explicit
                && window.class_name == "ApplicationFrameWindow"
                && is_window_cloaked(window.target.hwnd());
            let stub_owned_app = !menu
                && native::desktop_windows::has_hidden_stub_owner_chain(
                    window,
                    &desktop,
                    &by_window_hwnd,
                    |owner_id| {
                        old.contains(&owner_id)
                            || self.desktop_apps.contains_key(&owner_id)
                            || self
                                .applications
                                .values()
                                .any(|app| app.seeds.contains(&owner_id))
                    },
                );
            facts.push(Facts {
                id,
                pid: window.snapshot.pid,
                hosted_pid,
                parent: if stub_owned_app {
                    None
                } else {
                    owner.and_then(|owner| by_handle.get(&(owner.0 as usize)).copied())
                },
                menu,
                independent: !menu
                    && !hosted_core_surface
                    && !cloaked_uwp_frame
                    && (owner.is_none() || stub_owned_app)
                    && window.style.0 & WS_CHILD.0 == 0
                    && (window.extended_style.0 & WS_EX_TOOLWINDOW.0 == 0
                        || native::desktop_windows::is_interactive_system_dialog(
                            &window.class_name,
                            window.extended_style,
                        )),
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
                prior_windows: app.prior_windows.clone(),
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
        admit_owned(&facts, &grants, desktop_owned, &mut admitted);
        // A former desktop root may now belong to another root as a popup.
        desktop_apps.retain(|window, app| admitted.get(window).is_none_or(|r| r.app_id == *app));
        desktop::fit_families(&mut admitted, &desktop_apps, mapped, &old)?;
        // Do not reserve an application identity for a new family which was
        // never published. Hidden, previously admitted roots keep theirs.
        desktop_apps.retain(|window, _| {
            admitted.contains_key(window) || self.desktop_apps.contains_key(window)
        });
        let mut members = HashMap::new();
        let mut app_names = self.app_names.borrow_mut();
        for window in desktop.windows {
            let id = window.target.id().value();
            if let Some(relation) = admitted.get(&id) {
                let identity = if relation.role == WindowRole::Independent {
                    app_names.resolve_identity(&window.target, &window.snapshot)
                } else {
                    crate::app_identity::ResolvedIdentity::default()
                };
                members.insert(
                    id,
                    Member {
                        target: window.target,
                        snapshot: window.snapshot,
                        app_id: relation.app_id,
                        app_name: identity.app_name,
                        app_group_id: identity.app_group_id,
                        parent: relation.parent,
                        role: relation.role,
                        no_activate: (window.extended_style.0 & WS_EX_NOACTIVATE.0) != 0,
                        click_through: (window.extended_style.0 & WS_EX_TRANSPARENT.0) != 0,
                        transient_popup: self.transient_popups.contains(&id),
                        z_order: window.z_order,
                    },
                );
            }
        }
        drop(app_names);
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
        self.transient_popups
            .retain(|id| self.members.contains_key(id));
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

pub(crate) fn select_activation_target(members: &[Member]) -> Option<&Member> {
    members
        .iter()
        .find(|m| !m.snapshot.minimized && m.snapshot.foreground && m.activatable())
        .or_else(|| {
            members
                .iter()
                .find(|m| !m.snapshot.minimized && m.activatable())
        })
        .or_else(|| members.iter().find(|m| m.activatable()))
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

fn is_hosted_core_window_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Windows.UI.Core.CoreWindow" | "Windows.UI.Core.CoreComponentInputSource"
    )
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;

    // SAFETY: bounded read-only DWM attribute query into stack storage.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
}

fn is_reparented_child(target: &TrackedWindow) -> Result<bool> {
    let hwnd = target.hwnd();

    // SAFETY: read-only style and root-ancestor queries on the retained HWND,
    // immediately revalidated below against the tracked window lifetime.
    let (root, style, failure) = unsafe {
        SetLastError(WIN32_ERROR(0));
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let failure = (style == 0 && GetLastError().0 != 0).then(windows::core::Error::from_thread);
        (GetAncestor(hwnd, GA_ROOT), style as u32, failure)
    };

    match target.validate() {
        Ok(()) => {
            if let Some(failure) = failure {
                return Err(failure.into());
            }
            Ok((style & WS_CHILD.0 != 0) || (!root.0.is_null() && root != hwnd))
        }
        Err(
            anyremote_windows_control::Error::StaleTarget
            | anyremote_windows_control::Error::Closed,
        ) => Ok(true),
        Err(error) => Err(error.into()),
    }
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
        admit_owned(facts, grants, None, &mut roots);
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
            hosted_pid: 10,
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
            prior_windows: HashSet::new(),
        }
    }

    #[test]
    fn repeated_single_process_launches_route_new_windows_to_newest_grant_and_support_hosted_uwp() {
        let mut first = grant(1, 0, false);
        first.seeds.clear();
        first.managed = vec![50];

        let mut second = grant(2, 0, false);
        second.seeds.clear();
        second.managed = vec![50];
        second.prior_windows = HashSet::from([10]);

        let mut uwp_grant = grant(3, 0, false);
        uwp_grant.seeds.clear();
        uwp_grant.managed = vec![99];

        let w1 = Facts {
            id: 10,
            pid: 50,
            hosted_pid: 50,
            parent: None,
            menu: false,
            independent: true,
        };
        let w2 = Facts {
            id: 11,
            pid: 50,
            hosted_pid: 50,
            parent: None,
            menu: false,
            independent: true,
        };
        let uwp_frame = Facts {
            id: 12,
            pid: 400,       // ApplicationFrameHost.exe
            hosted_pid: 99, // CalculatorApp.exe CoreWindow
            parent: None,
            menu: false,
            independent: true,
        };
        let unrelated_uwp_frame = Facts {
            id: 13,
            pid: 400,
            hosted_pid: 88, // Other UWP app in same ApplicationFrameHost.exe
            parent: None,
            menu: false,
            independent: true,
        };

        let admitted = admit(
            &[w1, w2, uwp_frame, unrelated_uwp_frame],
            &[first, second, uwp_grant],
        );
        assert_eq!(admitted[&10].app_id, 1);
        assert_eq!(admitted[&11].app_id, 2);
        assert_eq!(admitted[&12].app_id, 3);
        assert!(!admitted.contains_key(&13));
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
        admit_owned(&facts, &grants, None, &mut roots);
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

        let desktop_owned = HashSet::from([5]);
        admit_owned(&facts, &grants, Some(&desktop_owned), &mut roots);
        assert_eq!(
            roots[&5],
            Relation {
                app_id: 12,
                parent: Some(3),
                role: WindowRole::Owned
            }
        );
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

    #[test]
    fn reparenting_an_admitted_managed_window_into_a_child_retires_it_without_poisoning_observation()
     {
        crate::runtime::native_test_desktop::run(|| {
            use anyremote_windows_control::{Error as ControlError, WindowTracker};
            use std::time::{Duration, Instant};
            use windows::{Win32::System::Threading::GetCurrentThreadId, core::w};

            #[link(name = "imm32")]
            unsafe extern "system" {
                fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
            }

            struct OwnedWindow(HWND);
            impl Drop for OwnedWindow {
                fn drop(&mut self) {
                    // SAFETY: destroys the private test HWND created on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // SAFETY: visible only on the owned private test desktop with activation disabled.
            let host_frame = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("frame"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    20,
                    20,
                    360,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            // SAFETY: initially top-level window on the private test desktop before reparenting.
            let transient_top = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("transient"),
                    WS_POPUP | WS_VISIBLE,
                    40,
                    40,
                    200,
                    140,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            let tracker = WindowTracker::new().unwrap();
            let frame_target = tracker.track(host_frame.0).unwrap();
            let transient_target = tracker.track(transient_top.0).unwrap();

            let discover = || {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match tracker.discover() {
                        Ok(desktop) => break desktop,
                        Err(ControlError::StateChanged) if Instant::now() < deadline => {
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("private desktop discover failed: {error}"),
                    }
                }
            };

            let mut catalog = Catalog::default();
            let app_id = catalog.reserve_managed().unwrap();
            catalog
                .update_managed(
                    app_id,
                    vec![native::ProcessLease::open(std::process::id()).unwrap()],
                )
                .unwrap();

            let initial = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            catalog.apply(initial);
            assert!(catalog.members.contains_key(&frame_target.id().value()));
            assert!(catalog.members.contains_key(&transient_target.id().value()));

            // Reparent transient_top inside host_frame as a child surface, matching UWP CoreWindow hosting.
            // SAFETY: both HWNDs belong to this private-desktop test thread.
            unsafe {
                let _ = SetParent(transient_top.0, Some(host_frame.0)).unwrap();
                let current_style = GetWindowLongPtrW(transient_top.0, GWL_STYLE) as u32;
                let child_style = (current_style & !WS_POPUP.0) | WS_CHILD.0;
                SetWindowLongPtrW(transient_top.0, GWL_STYLE, child_style as isize);
            }

            assert!(transient_target.validate().is_ok());
            assert!(is_reparented_child(&transient_target).unwrap());

            let after = catalog
                .observe(discover(), None, &Default::default())
                .expect("reparented child must retire cleanly instead of returning StateChanged");
            let changes = catalog.apply(after);
            assert!(changes.closed.contains(&transient_target.id().value()));
            assert!(!catalog.members.contains_key(&transient_target.id().value()));
            assert!(catalog.members.contains_key(&frame_target.id().value()));
        });
    }

    #[test]
    fn hiding_a_managed_window_retires_it_as_closed_and_reshowing_readmits_it() {
        crate::runtime::native_test_desktop::run(|| {
            use anyremote_windows_control::{Error as ControlError, WindowTracker};
            use std::time::{Duration, Instant};
            use windows::{Win32::System::Threading::GetCurrentThreadId, core::w};

            #[link(name = "imm32")]
            unsafe extern "system" {
                fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
            }

            struct OwnedWindow(HWND);
            impl Drop for OwnedWindow {
                fn drop(&mut self) {
                    // SAFETY: destroys the private test HWND created on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // SAFETY: visible only on the owned private test desktop with activation disabled.
            let win = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("tray-hiding-app"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    20,
                    20,
                    360,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            let tracker = WindowTracker::new().unwrap();
            let target = tracker.track(win.0).unwrap();

            let discover = || {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match tracker.discover() {
                        Ok(desktop) => break desktop,
                        Err(ControlError::StateChanged) if Instant::now() < deadline => {
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("private desktop discover failed: {error}"),
                    }
                }
            };

            let mut catalog = Catalog::default();
            let app_id = catalog.reserve_managed().unwrap();
            catalog
                .update_managed(
                    app_id,
                    vec![native::ProcessLease::open(std::process::id()).unwrap()],
                )
                .unwrap();

            let initial = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            catalog.apply(initial);
            assert!(catalog.members.contains_key(&target.id().value()));

            // Simulate closing to system tray (ShowWindow(SW_HIDE)).
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(win.0, SW_HIDE);
            }
            let hidden = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            let changes = catalog.apply(hidden);
            assert!(
                changes.closed.contains(&target.id().value()),
                "hiding a managed window must emit WindowClosed so clients tear down the mapping"
            );
            assert!(!catalog.members.contains_key(&target.id().value()));

            // Restoring from tray (ShowWindow(SW_SHOWNOACTIVATE)) re-admits the window cleanly.
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(win.0, SW_SHOWNOACTIVATE);
            }
            let shown = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            let shown_changes = catalog.apply(shown);
            assert!(shown_changes.closed.is_empty());
            assert!(catalog.members.contains_key(&target.id().value()));
            assert_eq!(catalog.members[&target.id().value()].app_id, app_id);
        });
    }

    #[test]
    fn transient_popup_admits_toolwindow_popup_and_retires_when_hidden() {
        crate::runtime::native_test_desktop::run(|| {
            use anyremote_windows_control::{Error as ControlError, WindowTracker};
            use std::time::{Duration, Instant};
            use windows::{Win32::System::Threading::GetCurrentThreadId, core::w};

            #[link(name = "imm32")]
            unsafe extern "system" {
                fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
            }

            struct OwnedWindow(HWND);
            impl Drop for OwnedWindow {
                fn drop(&mut self) {
                    // SAFETY: destroys only this private test HWND on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // Simulate a tray context menu (WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST).
            // SAFETY: visible only on the owned private test desktop with activation disabled.
            let popup = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("STATIC"),
                    w!("tray-menu"),
                    WS_POPUP | WS_VISIBLE,
                    20,
                    20,
                    220,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            let tracker = WindowTracker::new().unwrap();
            let target = tracker.track(popup.0).unwrap();
            let popup_id = target.id().value();

            let discover = || {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match tracker.discover() {
                        Ok(desktop) => break desktop,
                        Err(ControlError::StateChanged) if Instant::now() < deadline => {
                            std::thread::yield_now();
                        }
                        Err(error) => panic!("private desktop discover failed: {error}"),
                    }
                }
            };

            let mut catalog = Catalog::default();
            let empty_desktop = native::desktop_windows::DesktopEligible::default();
            catalog.admit_transient_popup(popup_id);

            let obs = catalog
                .observe(discover(), Some(&empty_desktop), &Default::default())
                .unwrap();
            catalog.apply(obs);
            let member = catalog.members.get(&popup_id).expect("popup admitted");
            assert!(member.transient_popup);
            assert!(member.activatable());
            let info = member.info().unwrap();
            assert!(info.transient_popup);
            assert_eq!(
                info.frame,
                Some(anyremote_session::WindowFrame {
                    system_caption: false,
                    can_minimize: false,
                    can_maximize: false,
                    can_resize: false,
                })
            );

            // Hiding the popup (e.g. menu item clicked or dismissed) retires it immediately.
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(popup.0, SW_HIDE);
            }
            let after = catalog
                .observe(discover(), Some(&empty_desktop), &Default::default())
                .unwrap();
            let changes = catalog.apply(after);
            assert!(changes.closed.contains(&popup_id));
            assert!(!catalog.is_transient_popup(popup_id));
        });
    }
}
