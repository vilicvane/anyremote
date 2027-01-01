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
    unadmitted_diagnosed_ids: Vec<u64>,
    unadmitted_diagnostic_count: u8,
}

struct Facts {
    id: u64,
    pid: u32,
    hosted_pid: u32,
    thread_id: u32,
    parent: Option<u64>,
    menu: bool,
    independent: bool,
    same_thread_popup: bool,
    visible_non_minimized: bool,
    foreground: bool,
    z_order: u32,
    rect: anyremote_windows_control::Rect,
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

fn rects_intersect(a: anyremote_windows_control::Rect, b: anyremote_windows_control::Rect) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn rect_distance_sq(
    a: anyremote_windows_control::Rect,
    b: anyremote_windows_control::Rect,
) -> u128 {
    let dx = if a.right < b.left {
        i128::from(b.left) - i128::from(a.right)
    } else if b.right < a.left {
        i128::from(a.left) - i128::from(b.right)
    } else {
        0
    };
    let dy = if a.bottom < b.top {
        i128::from(b.top) - i128::from(a.bottom)
    } else if b.bottom < a.top {
        i128::from(a.top) - i128::from(b.bottom)
    } else {
        0
    };
    (dx * dx + dy * dy) as u128
}

/// Admits unowned or hidden-helper-owned `WS_EX_TOOLWINDOW` / frameless
/// `WS_POPUP` surfaces (such as Qt 5 `Qt::Popup` emoji pickers and floating
/// popovers) into the matching visible independent root on the exact same
/// `(pid, thread_id)`, then follows any nested explicit `GW_OWNER` children.
fn admit_same_thread_popups(
    facts: &[Facts],
    grants: &[Grant],
    desktop_owned: Option<&HashSet<u64>>,
    mapped: &HashSet<u64>,
    admitted: &mut HashMap<u64, Relation>,
) {
    let mut added = false;
    for fact in facts {
        if !fact.same_thread_popup
            || !fact.visible_non_minimized
            || fact.thread_id == 0
            || admitted.contains_key(&fact.id)
        {
            continue;
        }
        let parent = facts
            .iter()
            .filter_map(|candidate| {
                let relation = admitted.get(&candidate.id)?;
                if relation.role != WindowRole::Independent
                    || !candidate.visible_non_minimized
                    || candidate.pid != fact.pid
                    || candidate.thread_id != fact.thread_id
                {
                    return None;
                }
                let authorized = desktop_owned.is_some_and(|owned| owned.contains(&fact.id))
                    || grants.iter().any(|grant| {
                        grant.app_id == relation.app_id
                            && (grant.process == Some(fact.pid)
                                || grant.managed.contains(&fact.pid)
                                || grant.seeds.contains(&candidate.id))
                    });
                if !authorized {
                    return None;
                }
                let intersects = rects_intersect(candidate.rect, fact.rect);
                let dist = rect_distance_sq(candidate.rect, fact.rect);
                Some((
                    (
                        !intersects,
                        !candidate.foreground,
                        !mapped.contains(&candidate.id),
                        dist,
                        candidate.z_order,
                    ),
                    candidate.id,
                    relation.app_id,
                ))
            })
            .min_by_key(|(rank, _, _)| *rank);
        if let Some((_, parent_id, app_id)) = parent {
            admitted.insert(
                fact.id,
                Relation {
                    app_id,
                    parent: Some(parent_id),
                    role: WindowRole::Owned,
                },
            );
            added = true;
        }
    }
    if added {
        admit_owned(facts, grants, desktop_owned, admitted);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrayPopupMeta {
    anchor: Option<[i32; 2]>,
    hover: bool,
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
    pub popup_anchor_remote: Option<[i32; 2]>,
    pub floating_overlay: bool,
    pub z_order: u32,
}

impl Member {
    pub fn activatable(&self) -> bool {
        self.snapshot.visible
            && self.snapshot.enabled
            && (self.transient_popup
                || self.floating_overlay
                || (self.role != WindowRole::Menu && !self.no_activate))
    }

    pub(crate) fn effective_foreground(&self) -> bool {
        self.snapshot.foreground
            || (self.transient_popup
                && self.snapshot.visible
                && !self.snapshot.minimized
                && transient_popup_is_foreground(&self.snapshot))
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
        let mode = if self.transient_popup || self.floating_overlay {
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
        let fullscreen = !self.transient_popup
            && !self.floating_overlay
            && self.role == WindowRole::Independent
            && native::is_monitor_fullscreen(&self.target, &self.snapshot);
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
            geometry: if self.role == WindowRole::Independent {
                crate::window_stream::geometry(
                    &self.snapshot,
                    [self.snapshot.window.left, self.snapshot.window.top],
                )
            } else {
                crate::window_stream::owned_geometry(
                    &self.snapshot,
                    [self.snapshot.window.left, self.snapshot.window.top],
                )
            },
            visible: self.snapshot.visible,
            enabled: self.snapshot.enabled,
            minimized: self.snapshot.minimized,
            mode,
            foreground: self.effective_foreground(),
            transient_popup: self.transient_popup,
            popup_anchor_remote: self.popup_anchor_remote,
            floating_overlay: self.floating_overlay,
            no_activate: self.no_activate,
            fullscreen,
        })
    }
}

pub(crate) fn transient_popup_is_foreground(
    snapshot: &anyremote_windows_control::WindowSnapshot,
) -> bool {
    if snapshot.foreground {
        return true;
    }
    if snapshot.thread_id == 0 {
        return false;
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        GUI_INMENUMODE, GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo,
        GetWindowThreadProcessId, IsWindowVisible,
    };
    // SAFETY: read-only foreground & GUI thread queries on the active desktop.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        if fg == snapshot.hwnd {
            return true;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(snapshot.thread_id, &mut info).is_err() {
            return false;
        }
        let is_menu_owner = info.flags.contains(GUI_INMENUMODE)
            && !info.hwndMenuOwner.0.is_null()
            && info.hwndMenuOwner == fg;
        let is_popup_owner =
            snapshot.owner == Some(fg) && (info.hwndActive == fg || info.hwndCapture == fg);
        let same_thread_hidden_owner = GetWindowThreadProcessId(fg, None) == snapshot.thread_id
            && !IsWindowVisible(fg).as_bool()
            && (info.hwndActive == fg || info.hwndCapture == fg);
        is_menu_owner || is_popup_owner || same_thread_hidden_owner
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    applications: HashMap<u64, Application>,
    // A desktop-discovered root has a directory identity, never a process
    // grant or a managed Job. Keep its identity across hide/show while the
    // tracker still observes the same lifetime on the authorized desktop.
    desktop_apps: HashMap<u64, u64>,
    /// Standalone transient popups (such as notification-area context menus
    /// and hover flyouts) tagged with their triggering remote anchor until
    /// they hide or close.
    transient_popups: HashMap<u64, TrayPopupMeta>,
    /// Transient popups that were explicitly dismissed on client detach and
    /// must not be re-absorbed into their parent app's window family while
    /// they finish hiding asynchronously.
    dismissed_transient_popups: HashSet<u64>,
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
    still_visible_dismissed: HashSet<u64>,
    unadmitted_diagnosed: Vec<(u64, Vec<u64>)>,
    changes: Changes,
}

#[derive(Clone, PartialEq, Eq)]
struct MemberInfoKey {
    event_revision: u64,
    display_generation: u64,
    app_id: u64,
    parent: Option<u64>,
    role: WindowRole,
    transient_popup: bool,
    popup_anchor_remote: Option<[i32; 2]>,
    floating_overlay: bool,
    no_activate: bool,
    window: anyremote_windows_control::Rect,
    client: anyremote_windows_control::Rect,
    dpi: u32,
    visible: bool,
    enabled: bool,
    minimized: bool,
    maximized: bool,
    foreground: bool,
    app_name: Option<String>,
    app_group_id: Option<String>,
}

impl MemberInfoKey {
    fn for_member(member: &Member, display_generation: u64) -> Self {
        Self {
            event_revision: member.target.event_revision(),
            display_generation,
            app_id: member.app_id,
            parent: member.parent,
            role: member.role,
            transient_popup: member.transient_popup,
            popup_anchor_remote: member.popup_anchor_remote,
            floating_overlay: member.floating_overlay,
            no_activate: member.no_activate,
            window: member.snapshot.window,
            client: member.snapshot.client,
            dpi: member.snapshot.dpi,
            visible: member.snapshot.visible,
            enabled: member.snapshot.enabled,
            minimized: member.snapshot.minimized,
            maximized: member.snapshot.maximized,
            foreground: member.effective_foreground(),
            app_name: member.app_name.clone(),
            app_group_id: member.app_group_id.clone(),
        }
    }
}

/// Cross-sweep cache of resolved [`WindowInfo`] rows so unchanged catalog
/// members reuse expensive `monitor_dpi`, `window_frame`, and `fullscreen`
/// queries while always reading live `title` via `GetWindowTextW` (which can
/// mutate synchronously before its asynchronous `EVENT_OBJECT_NAMECHANGE`
/// lands on the WinEvent thread).
#[derive(Default)]
pub(crate) struct DirectoryInfoCache {
    entries: HashMap<u64, (MemberInfoKey, WindowInfo)>,
}

impl Observation {
    pub(crate) fn members(&self) -> &HashMap<u64, Member> {
        &self.members
    }

    pub(crate) fn is_desktop_root(&self, window_id: u64) -> bool {
        self.desktop_apps.contains_key(&window_id)
    }

    /// Stages a single-instance / console handoff seed directly on the
    /// uncommitted observation so `directory_cached()` publishes the adopted
    /// `app_id` on the initial `WindowOpened` event without mutating `Catalog`
    /// before the revision fence and `published = true` commit boundary.
    pub(crate) fn stage_handoff_seed(
        &mut self,
        catalog: &Catalog,
        app_id: u64,
        window_id: u64,
    ) -> Result<()> {
        if !catalog.applications.contains_key(&app_id) {
            anyhow::bail!("managed APP identity is retired");
        }
        let target = self
            .members
            .get(&window_id)
            .context("handoff candidate is no longer in observation")?
            .target
            .clone();
        target.validate()?;
        let parents: HashMap<u64, Option<u64>> = self
            .members
            .iter()
            .map(|(&id, member)| (id, member.parent))
            .collect();
        for (&id, member) in &mut self.members {
            if id == window_id
                || descends(id, window_id, |child| {
                    parents.get(&child).copied().flatten()
                })
            {
                member.app_id = app_id;
            }
        }
        self.desktop_apps.remove(&window_id);
        Ok(())
    }

    pub(crate) fn recompute_applications_closed(
        &mut self,
        catalog: &Catalog,
        staged_apps: &HashSet<u64>,
    ) {
        let mut applications_closed: Vec<_> = catalog
            .applications
            .keys()
            .copied()
            .filter(|id| {
                (catalog.applications[id].managed.is_none() || staged_apps.contains(id))
                    && !self.members.values().any(|member| member.app_id == *id)
            })
            .collect();
        applications_closed.extend(
            catalog.desktop_apps.iter().filter_map(|(window, app)| {
                (!self.desktop_apps.contains_key(window)).then_some(*app)
            }),
        );
        applications_closed.sort_unstable();
        applications_closed.dedup();
        self.changes.applications_closed = applications_closed;
    }

    pub fn directory_cached(
        &self,
        cache: &mut DirectoryInfoCache,
        display_generation: u64,
    ) -> Result<HashMap<u64, WindowInfo>> {
        let mut out = HashMap::with_capacity(self.members.len());
        let mut next_cache = HashMap::with_capacity(self.members.len());
        for (&id, member) in &self.members {
            let key = MemberInfoKey::for_member(member, display_generation);
            if let Some((cached_key, cached_info)) = cache.entries.get(&id)
                && *cached_key == key
            {
                let raw_title = native::title(&member.target)?;
                let title = if raw_title.trim().is_empty() && member.role == WindowRole::Independent
                {
                    member.app_name.clone().unwrap_or(raw_title)
                } else {
                    raw_title
                };
                let mut info = cached_info.clone();
                info.title = title;
                out.insert(id, info.clone());
                next_cache.insert(id, (key, info));
                continue;
            }
            let info = member.info()?;
            let key_after = MemberInfoKey::for_member(member, display_generation);
            if key_after.event_revision == key.event_revision {
                next_cache.insert(id, (key_after, info.clone()));
            }
            out.insert(id, info);
        }
        cache.entries = next_cache;
        Ok(out)
    }
}

impl Catalog {
    pub(crate) fn admit_transient_popup(
        &mut self,
        window_id: u64,
        anchor: Option<[i32; 2]>,
        hover: bool,
    ) {
        self.dismissed_transient_popups.remove(&window_id);
        self.transient_popups.clear();
        self.transient_popups
            .insert(window_id, TrayPopupMeta { anchor, hover });
    }

    pub(crate) fn update_transient_popup_anchor(
        &mut self,
        window_id: u64,
        anchor: Option<[i32; 2]>,
    ) -> bool {
        if let Some(meta) = self.transient_popups.get_mut(&window_id)
            && meta.anchor != anchor
        {
            meta.anchor = anchor;
            return true;
        }
        false
    }

    pub(crate) fn retire_transient_popup(&mut self, window_id: u64) -> bool {
        if self.transient_popups.remove(&window_id).is_some() {
            self.dismissed_transient_popups.insert(window_id);
            true
        } else {
            false
        }
    }

    pub(crate) fn is_transient_popup(&self, window_id: u64) -> bool {
        self.transient_popups.contains_key(&window_id)
    }

    pub(crate) fn is_reusable_transient_popup(&self, window_id: u64) -> bool {
        self.transient_popups.contains_key(&window_id)
            || self.dismissed_transient_popups.contains(&window_id)
    }

    pub(crate) fn transient_popup_hwnds(&self) -> Vec<isize> {
        self.transient_popups
            .keys()
            .chain(self.dismissed_transient_popups.iter())
            .filter_map(|id| self.members.get(id).map(|m| m.target.hwnd().0 as isize))
            .collect()
    }

    /// Screen bounds of currently live hover-admitted transient popups ONLY
    /// (excluding unrelated floating overlays or right-click context menus).
    pub(crate) fn hover_popup_rects(&self) -> Vec<[i32; 4]> {
        self.transient_popups
            .iter()
            .filter(|(_, meta)| meta.hover)
            .filter_map(|(id, _)| {
                let r = self.members.get(id)?.snapshot.window;
                Some([r.left, r.top, r.right, r.bottom])
            })
            .collect()
    }

    pub(crate) fn is_floating_overlay(&self, window_id: u64) -> bool {
        self.members
            .get(&window_id)
            .is_some_and(|member| member.floating_overlay)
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
                unadmitted_diagnosed_ids: Vec::new(),
                unadmitted_diagnostic_count: 0,
            },
        );
        Ok(self.next_app)
    }

    /// Adopts an already-authorized desktop or previously handoff-adopted
    /// unmapped window into a pending single-instance launch identity after its
    /// short-lived launcher shim hands off and exits.
    pub fn bind_handoff_seed(
        &mut self,
        id: u64,
        target: &TrackedWindow,
        previous_handoff_app: Option<u64>,
    ) -> Result<()> {
        target.validate()?;
        let window_id = target.id().value();
        if !self.applications.contains_key(&id) {
            anyhow::bail!("managed APP identity is retired");
        }
        self.commit_staged_handoff_seed(id, window_id, previous_handoff_app);
        Ok(())
    }

    /// Infallible post-fence commit for a handoff seed previously validated and
    /// staged via [`Observation::stage_handoff_seed`].
    pub(crate) fn commit_staged_handoff_seed(
        &mut self,
        id: u64,
        window_id: u64,
        previous_handoff_app: Option<u64>,
    ) {
        if let Some(previous_id) = previous_handoff_app
            && previous_id != id
            && let Some(previous) = self.applications.get_mut(&previous_id)
        {
            previous.seeds.remove(&window_id);
        }
        if let Some(app) = self.applications.get_mut(&id) {
            app.seeds.insert(window_id);
            // Switch lifetime tracking from the exited launcher shim job to the
            // explicit window seed so Catalog closes the APP once this window closes.
            app.managed = None;
        }
    }
    pub(crate) fn managed_contains_pid(&self, id: u64, pid: u32) -> bool {
        self.applications.get(&id).is_some_and(|app| {
            app.process
                .iter()
                .chain(app.managed.iter().flatten())
                .any(|p| p.pid() == pid && p.alive())
        })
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
                    unadmitted_diagnosed_ids: Vec::new(),
                    unadmitted_diagnostic_count: 0,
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
                popup_anchor_remote: None,
                floating_overlay: false,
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
        let still_visible_dismissed: HashSet<u64> = desktop
            .windows
            .iter()
            .filter_map(|window| {
                let id = window.target.id().value();
                (self.dismissed_transient_popups.contains(&id)
                    && window.snapshot.visible
                    && !window.snapshot.minimized
                    && window.snapshot.window.width() > 0
                    && window.snapshot.window.height() > 0)
                    .then_some(id)
            })
            .collect();
        let combined_desktop_roots: Option<HashSet<u64>> = desktop_grant.map(|grant| {
            let mut roots = grant.roots.clone();
            roots.retain(|id| !self.dismissed_transient_popups.contains(id));
            for window in &desktop.windows {
                let id = window.target.id().value();
                if self.transient_popups.contains_key(&id)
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
        let desktop_overlays = desktop_grant.map(|grant| &grant.overlays);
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
        // SAFETY: read-only optional shell and desktop handles for same-thread popup filtering.
        let (shell_hwnd, desktop_hwnd) = unsafe { (GetShellWindow(), GetDesktopWindow()) };
        let mut shell_pid = 0u32;
        // SAFETY: read-only optional shell PID lookup; absent shell retains PID 0.
        unsafe { GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid)) };
        // Compute topological ownership once per window with one consistent
        // retained-root predicate across both passes, collapsing hidden/zero-
        // extent stubs and excluded modal dimming backdrops along `GW_OWNER`.
        let is_retained_root = |owner_id: u64| {
            old.contains(&owner_id)
                || self.desktop_apps.contains_key(&owner_id)
                || self
                    .applications
                    .values()
                    .any(|app| app.seeds.contains(&owner_id))
        };
        let effective_owners: Vec<native::desktop_windows::EffectiveOwner> = desktop
            .windows
            .iter()
            .map(|window| {
                if window.class_name == "#32768" {
                    match window
                        .snapshot
                        .owner
                        .or_else(|| menu_owner(window.snapshot.thread_id))
                    {
                        Some(first_owner) => native::desktop_windows::resolve_owner_chain(
                            window.snapshot.hwnd,
                            first_owner,
                            &desktop,
                            &by_window_hwnd,
                            is_retained_root,
                        ),
                        None => native::desktop_windows::EffectiveOwner::Blocked {
                            unavailable_gap: false,
                        },
                    }
                } else {
                    native::desktop_windows::resolve_effective_owner(
                        window,
                        &desktop,
                        &by_window_hwnd,
                        is_retained_root,
                    )
                }
            })
            .collect();
        let mut threads_with_root: HashSet<(u32, u32)> = HashSet::new();
        for (window, &effective_owner) in desktop.windows.iter().zip(&effective_owners) {
            let id = window.target.id().value();
            if self.dismissed_transient_popups.contains(&id) {
                continue;
            }
            let explicit = self
                .applications
                .values()
                .any(|app| app.seeds.contains(&id));
            if !explicit && native::desktop_windows::is_dimmer_or_dismiss_backdrop(window) {
                continue;
            }
            // On Windows, a normal taskbar-minimized window retains WS_VISIBLE.
            // Clearing WS_VISIBLE (even alongside WS_MINIMIZE, as some apps do
            // when closing to the notification area) means the window is hidden.
            let hidden = !window.snapshot.visible;
            let empty = !window.snapshot.minimized
                && (window.snapshot.window.width() == 0 || window.snapshot.window.height() == 0);
            if hidden || empty {
                continue;
            }
            let unowned = window.class_name != "#32768"
                && matches!(
                    effective_owner,
                    native::desktop_windows::EffectiveOwner::Unowned
                );
            let is_desktop_ordinary_root = desktop_roots.is_some_and(|roots| roots.contains(&id))
                && !desktop_overlays.is_some_and(|overlays| overlays.contains(&id))
                && !self.transient_popups.contains_key(&id);
            let ordinary_candidate = window.class_name != "#32768"
                && !is_hosted_core_window_class(&window.class_name)
                && (window.style.0 & WS_CHILD.0) == 0
                && (window.extended_style.0 & WS_EX_TOOLWINDOW.0) == 0
                && (window.extended_style.0 & WS_EX_NOACTIVATE.0) == 0
                && !native::desktop_windows::is_frameless_popup(window, unowned);
            if !window.snapshot.minimized
                && (explicit || is_desktop_ordinary_root || (ordinary_candidate && unowned))
            {
                threads_with_root.insert((window.snapshot.pid, window.snapshot.thread_id));
            }
        }
        let mut facts = Vec::new();
        for (window, &effective_owner) in desktop.windows.iter().zip(&effective_owners) {
            let id = window.target.id().value();
            if self.dismissed_transient_popups.contains(&id) {
                continue;
            }
            let explicit = self
                .applications
                .values()
                .any(|app| app.seeds.contains(&id));
            if !explicit && native::desktop_windows::is_dimmer_or_dismiss_backdrop(window) {
                continue;
            }
            let allow_hidden_seed = self
                .applications
                .values()
                .any(|app| app.hidden_seeds.contains(&id))
                || self.members.get(&id).is_some_and(|m| !m.snapshot.visible);
            let hidden = !window.snapshot.visible;
            let empty = !window.snapshot.minimized
                && (window.snapshot.window.width() == 0 || window.snapshot.window.height() == 0);
            if !allow_hidden_seed
                && !desktop_roots.is_some_and(|roots| roots.contains(&id))
                && (hidden || empty)
            {
                continue;
            }
            let menu = window.class_name == "#32768";
            let unowned = !menu
                && matches!(
                    effective_owner,
                    native::desktop_windows::EffectiveOwner::Unowned
                );
            if self
                .members
                .get(&id)
                .is_some_and(|member| !previous_desktop_apps.contains(&member.app_id))
                && matches!(
                    effective_owner,
                    native::desktop_windows::EffectiveOwner::Blocked {
                        unavailable_gap: true
                    }
                )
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
                && !desktop_roots.is_some_and(|roots| roots.contains(&id))
                && is_window_cloaked(window.target.hwnd());
            let is_transient = self.transient_popups.contains_key(&id);
            let is_desktop_overlay =
                desktop_overlays.is_some_and(|overlays| overlays.contains(&id));
            let has_thread_root =
                threads_with_root.contains(&(window.snapshot.pid, window.snapshot.thread_id));
            let tool_popup = !menu
                && !explicit
                && !is_transient
                && native::desktop_windows::is_same_thread_tool_popup(
                    window,
                    shell_pid,
                    shell_hwnd,
                    desktop_hwnd,
                );
            let is_frameless = !menu
                && !explicit
                && !is_transient
                && native::desktop_windows::is_frameless_popup(window, unowned);
            let frameless_popup = is_frameless && has_thread_root;
            let same_thread_popup = (tool_popup || frameless_popup)
                && (desktop_owned.is_some_and(|owned| owned.contains(&id))
                    || !is_window_cloaked(window.target.hwnd()));
            let visible_non_minimized = window.snapshot.visible
                && !window.snapshot.minimized
                && window.snapshot.window.width() > 0
                && window.snapshot.window.height() > 0;
            facts.push(Facts {
                id,
                pid: window.snapshot.pid,
                hosted_pid,
                thread_id: window.snapshot.thread_id,
                parent: match effective_owner {
                    native::desktop_windows::EffectiveOwner::OwnedBy(owner_hwnd) => {
                        by_handle.get(&(owner_hwnd.0 as usize)).copied()
                    }
                    _ => None,
                },
                menu,
                independent: !menu
                    && !hosted_core_surface
                    && !cloaked_uwp_frame
                    && !is_desktop_overlay
                    && !frameless_popup
                    && !(is_frameless && window.snapshot.owner.is_some())
                    && !(tool_popup && has_thread_root)
                    && unowned
                    && window.style.0 & WS_CHILD.0 == 0
                    && window.extended_style.0 & WS_EX_TOOLWINDOW.0 == 0,
                same_thread_popup,
                visible_non_minimized,
                foreground: window.snapshot.foreground,
                z_order: window.z_order,
                rect: window.snapshot.window,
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
        admit_same_thread_popups(&facts, &grants, desktop_owned, mapped, &mut admitted);
        // A former desktop root may now belong to another root as a popup.
        desktop_apps.retain(|window, app| admitted.get(window).is_none_or(|r| r.app_id == *app));
        desktop::fit_families(&mut admitted, &desktop_apps, mapped, &old)?;
        // Do not reserve an application identity for a new family which was
        // never published. Hidden, previously admitted roots keep theirs.
        desktop_apps.retain(|window, _| {
            admitted.contains_key(window) || self.desktop_apps.contains_key(window)
        });
        // Bounded diagnostic when a managed launch has non-empty visible
        // top-level windows on its process not bound to the launch app_id.
        // Re-logs (up to 4 times) when the unadmitted window ID set changes so
        // an initial splash or 0x0 helper cannot mask a later stuck dialog.
        const MAX_UNADMITTED_DIAGNOSTICS: u8 = 4;
        let mut unadmitted_diagnosed = Vec::new();
        for grant in &grants {
            let Some(app) = self.applications.get(&grant.app_id) else {
                continue;
            };
            if app.managed.is_none()
                || app.unadmitted_diagnostic_count >= MAX_UNADMITTED_DIAGNOSTICS
                || admitted
                    .values()
                    .any(|rel| rel.app_id == grant.app_id && rel.role == WindowRole::Independent)
            {
                continue;
            }
            let matching: Vec<_> = desktop
                .windows
                .iter()
                .filter(|w| {
                    w.snapshot.visible
                        && w.snapshot.window.width() > 0
                        && w.snapshot.window.height() > 0
                        && (grant.process == Some(w.snapshot.pid)
                            || grant.managed.contains(&w.snapshot.pid))
                        && admitted
                            .get(&w.target.id().value())
                            .is_none_or(|rel| rel.app_id != grant.app_id)
                })
                .collect();
            let mut ids: Vec<u64> = matching.iter().map(|w| w.target.id().value()).collect();
            ids.sort_unstable();
            if !ids.is_empty() && ids != app.unadmitted_diagnosed_ids {
                let summary: Vec<String> = matching
                    .into_iter()
                    .take(8)
                    .map(|w| {
                        format!(
                            "class={} style=0x{:08x} ex=0x{:08x} size={}x{} owners=[{}]",
                            w.class_name,
                            w.style.0,
                            w.extended_style.0,
                            w.snapshot.window.width(),
                            w.snapshot.window.height(),
                            describe_owner_chain(w.snapshot.owner),
                        )
                    })
                    .collect();
                crate::diagnostic!(
                    "managed launch app={} has visible window(s) not bound as ordinary root: {}",
                    grant.app_id,
                    summary.join("; ")
                );
                unadmitted_diagnosed.push((grant.app_id, ids));
            }
        }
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
                let tray_meta = self.transient_popups.get(&id).copied();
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
                        no_activate: (window.extended_style.0 & WS_EX_NOACTIVATE.0) != 0
                            || tray_meta.is_some_and(|m| m.hover),
                        click_through: (window.extended_style.0 & WS_EX_TRANSPARENT.0) != 0,
                        transient_popup: tray_meta.is_some(),
                        popup_anchor_remote: tray_meta.and_then(|m| m.anchor),
                        floating_overlay: relation.role == WindowRole::Independent
                            && tray_meta.is_none()
                            && desktop_overlays.is_some_and(|overlays| overlays.contains(&id)),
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
            still_visible_dismissed,
            unadmitted_diagnosed,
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
        for (id, ids) in observation.unadmitted_diagnosed {
            if let Some(app) = self.applications.get_mut(&id) {
                app.unadmitted_diagnosed_ids = ids;
                app.unadmitted_diagnostic_count = app.unadmitted_diagnostic_count.saturating_add(1);
            }
        }
        if let Some(latest) = observation.desktop_apps.values().max() {
            self.next_app = self.next_app.max(*latest);
        }
        self.members = observation.members;
        for app in self.applications.values_mut() {
            app.hidden_seeds.retain(|id| {
                self.members
                    .get(id)
                    .is_some_and(|member| !member.snapshot.visible)
            });
        }
        self.desktop_apps = observation.desktop_apps;
        self.transient_popups
            .retain(|id, _| self.members.contains_key(id));
        self.dismissed_transient_popups
            .retain(|id| observation.still_visible_dismissed.contains(id));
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

fn describe_owner_chain(mut owner: Option<HWND>) -> String {
    let mut hops = Vec::new();
    let mut seen = HashSet::new();
    while let Some(hwnd) = owner.filter(|h| !h.0.is_null() && hops.len() < 6) {
        if !seen.insert(hwnd.0 as usize) {
            hops.push("cycle".into());
            break;
        }
        let mut class = [0u16; 64];
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: read-only metadata queries on observed native owner handles.
        let (len, vis, has_rect, next) = unsafe {
            (
                GetClassNameW(hwnd, &mut class),
                IsWindowVisible(hwnd).as_bool(),
                GetWindowRect(hwnd, &mut rect).is_ok(),
                GetWindow(hwnd, GW_OWNER).ok().filter(|h| !h.0.is_null()),
            )
        };
        let name = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            "?".into()
        };
        let (w, h) = if has_rect {
            (rect.right - rect.left, rect.bottom - rect.top)
        } else {
            (0, 0)
        };
        hops.push(format!("{name}(vis={vis},{w}x{h})"));
        owner = next;
    }
    hops.join("->")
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
            thread_id: 100,
            parent,
            menu: false,
            independent: parent.is_none(),
            same_thread_popup: false,
            visible_non_minimized: true,
            foreground: false,
            z_order: id as u32,
            rect: anyremote_windows_control::Rect {
                left: 0,
                top: 0,
                right: 800,
                bottom: 600,
            },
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
            ..fact(10, None)
        };
        let w2 = Facts {
            id: 11,
            pid: 50,
            hosted_pid: 50,
            ..fact(11, None)
        };
        let uwp_frame = Facts {
            id: 12,
            pid: 400,       // ApplicationFrameHost.exe
            hosted_pid: 99, // CalculatorApp.exe CoreWindow
            ..fact(12, None)
        };
        let unrelated_uwp_frame = Facts {
            id: 13,
            pid: 400,
            hosted_pid: 88, // Other UWP app in same ApplicationFrameHost.exe
            ..fact(13, None)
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

            // Simulate minimize-to-tray that BOTH minimizes AND hides (WS_MINIMIZE
            // with WS_VISIBLE cleared — e.g. SW_MINIMIZE followed by SW_HIDE).
            // Ordinary taskbar-minimized windows retain WS_VISIBLE; clearing
            // WS_VISIBLE must retire the window immediately instead of keeping a
            // zombie minimized entry that later fails SetWindowMode(Restore).
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(win.0, SW_SHOWMINNOACTIVE);
                let _ = ShowWindow(win.0, SW_HIDE);
            }
            let hidden_iconic = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            let hidden_iconic_changes = catalog.apply(hidden_iconic);
            assert!(
                hidden_iconic_changes.closed.contains(&target.id().value()),
                "hiding an iconic managed window must retire it as closed"
            );
            assert!(!catalog.members.contains_key(&target.id().value()));

            // Restoring the hidden-iconic window re-admits it cleanly.
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(win.0, SW_RESTORE);
            }
            let restored = catalog
                .observe(discover(), None, &Default::default())
                .unwrap();
            let restored_changes = catalog.apply(restored);
            assert!(restored_changes.closed.is_empty());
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
            catalog.admit_transient_popup(popup_id, None, false);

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

    #[test]
    fn retired_transient_popup_is_not_reabsorbed_into_same_thread_parent_while_still_visible() {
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
                    // SAFETY: destroys only private-desktop test HWNDs on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // SAFETY: private-desktop parent + custom tray popup on the exact same thread.
            let parent = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("music-main"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    640,
                    480,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });
            // SAFETY: creates a private-desktop custom tray popup on the same thread as parent.
            let popup = OwnedWindow(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("STATIC"),
                    w!("custom-tray-menu"),
                    WS_POPUP | WS_VISIBLE,
                    200,
                    200,
                    180,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            let tracker = WindowTracker::new().unwrap();
            let _parent_target = tracker.track(parent.0).unwrap();
            let _popup_target = tracker.track(popup.0).unwrap();
            let parent_id = _parent_target.id().value();
            let popup_id = _popup_target.id().value();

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
            let mut desktop_grant = native::desktop_windows::DesktopEligible::default();
            desktop_grant.roots.insert(parent_id);
            desktop_grant.owned.insert(popup_id);
            catalog.admit_transient_popup(popup_id, None, false);

            let obs = catalog
                .observe(
                    discover(),
                    Some(&desktop_grant),
                    &HashSet::from([parent_id]),
                )
                .unwrap();
            catalog.apply(obs);
            assert!(catalog.is_transient_popup(popup_id));
            assert_eq!(catalog.family(parent_id).unwrap().len(), 1);

            // Detach retires the transient popup before the target app finishes hiding it.
            assert!(catalog.retire_transient_popup(popup_id));
            let after_retire = catalog
                .observe(
                    discover(),
                    Some(&desktop_grant),
                    &HashSet::from([parent_id]),
                )
                .unwrap();
            let changes = catalog.apply(after_retire);
            assert!(changes.closed.contains(&popup_id));
            assert!(
                !catalog.members.contains_key(&popup_id),
                "dismissing tray popup must not leak into parent app family"
            );
            assert_eq!(catalog.family(parent_id).unwrap().len(), 1);

            // Once the popup actually hides, the suppression clears and a later
            // explicit tray-popup re-admission works again.
            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(popup.0, SW_HIDE);
            }
            let hidden = catalog
                .observe(
                    discover(),
                    Some(&desktop_grant),
                    &HashSet::from([parent_id]),
                )
                .unwrap();
            catalog.apply(hidden);
            assert!(catalog.dismissed_transient_popups.is_empty());

            // SAFETY: mutates only this private-desktop test HWND.
            unsafe {
                let _ = ShowWindow(popup.0, SW_SHOWNOACTIVATE);
            }
            catalog.admit_transient_popup(popup_id, None, false);
            let reopened = catalog
                .observe(
                    discover(),
                    Some(&desktop_grant),
                    &HashSet::from([parent_id]),
                )
                .unwrap();
            catalog.apply(reopened);
            assert!(catalog.is_transient_popup(popup_id));
            assert!(catalog.members.contains_key(&popup_id));
        });
    }

    #[test]
    fn same_thread_unowned_tool_and_frameless_popups_join_parent_family_without_admitting_transparent_shims()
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
                    // SAFETY: destroys only private-desktop test HWNDs on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            let create =
                |ex: WINDOW_EX_STYLE, style: WINDOW_STYLE, rect: [i32; 4], owner: Option<HWND>| {
                    // SAFETY: visible only on the owned private test desktop.
                    OwnedWindow(unsafe {
                        CreateWindowExW(
                            ex,
                            w!("STATIC"),
                            w!("popup-test"),
                            style,
                            rect[0],
                            rect[1],
                            rect[2],
                            rect[3],
                            owner,
                            None,
                            None,
                            None,
                        )
                        .unwrap()
                    })
                };

            let main_win = create(
                WINDOW_EX_STYLE(0),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                [40, 40, 600, 480],
                None,
            );
            // Hidden helper window on the same thread (like Qt5's tray/message helper).
            let hidden_helper = create(
                WINDOW_EX_STYLE(0),
                WS_OVERLAPPEDWINDOW,
                [0, 0, 120, 40],
                None,
            );
            // Case 1: unowned Qt5 Qt::Popup / Qt::Tool emoji picker (WS_POPUP | WS_EX_TOOLWINDOW).
            let unowned_tool_popup = create(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                WS_POPUP | WS_VISIBLE,
                [100, 140, 320, 260],
                None,
            );
            // Case 2: hidden-helper-owned tool popup.
            let stub_owned_tool_popup = create(
                WS_EX_TOOLWINDOW,
                WS_POPUP | WS_VISIBLE,
                [140, 180, 260, 200],
                Some(hidden_helper.0),
            );
            // Case 3: unowned frameless WS_POPUP popover without WS_EX_TOOLWINDOW.
            let frameless_popup = create(
                WINDOW_EX_STYLE(0),
                WS_POPUP | WS_VISIBLE,
                [120, 160, 240, 200],
                None,
            );
            // Negative case: click-through transparent helper shim (like Tao Thread Event Target).
            let transparent_shim = create(
                WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                WS_POPUP | WS_VISIBLE,
                [0, 0, 13, 13],
                None,
            );

            let tracker = WindowTracker::new().unwrap();
            let main_tracked = tracker.track(main_win.0).unwrap();
            let tool_tracked = tracker.track(unowned_tool_popup.0).unwrap();
            let stub_tool_tracked = tracker.track(stub_owned_tool_popup.0).unwrap();
            let frameless_tracked = tracker.track(frameless_popup.0).unwrap();
            let shim_tracked = tracker.track(transparent_shim.0).unwrap();
            let main_id = main_tracked.id().value();
            let tool_id = tool_tracked.id().value();
            let stub_tool_id = stub_tool_tracked.id().value();
            let frameless_id = frameless_tracked.id().value();
            let shim_id = shim_tracked.id().value();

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

            let desktop = discover();
            let grant = native::desktop_windows::eligible(&tracker, &desktop, |_| false).unwrap();
            assert_eq!(grant.roots, HashSet::from([main_id]));
            assert!(grant.owned.contains(&tool_id));
            assert!(grant.owned.contains(&stub_tool_id));
            assert!(grant.owned.contains(&frameless_id));
            assert!(!grant.owned.contains(&shim_id));

            let mut catalog = Catalog::default();
            let obs = catalog
                .observe(desktop, Some(&grant), &HashSet::from([main_id]))
                .unwrap();
            catalog.apply(obs);

            assert_eq!(catalog.members[&main_id].role, WindowRole::Independent);
            for popup_id in [tool_id, stub_tool_id, frameless_id] {
                let member = catalog
                    .members
                    .get(&popup_id)
                    .expect("same-thread popup admitted into parent family");
                assert_eq!(member.role, WindowRole::Owned);
                assert_eq!(member.parent, Some(main_id));
                assert_eq!(member.app_id, catalog.members[&main_id].app_id);
            }
            assert!(!catalog.members.contains_key(&shim_id));
            let family_ids: HashSet<u64> = catalog
                .family(main_id)
                .unwrap()
                .into_iter()
                .map(|m| m.target.id().value())
                .collect();
            assert_eq!(
                family_ids,
                HashSet::from([main_id, tool_id, stub_tool_id, frameless_id])
            );
        });
    }

    #[test]
    fn directory_cached_reads_live_window_title_on_cache_hit() {
        crate::runtime::native_test_desktop::run(|| {
            use anyremote_windows_control::{Error as ControlError, WindowTracker};
            use std::time::{Duration, Instant};
            use windows::{
                Win32::{
                    System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::SetWindowTextW,
                },
                core::w,
            };

            #[link(name = "imm32")]
            unsafe extern "system" {
                fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
            }

            struct OwnedWindow(HWND);
            impl Drop for OwnedWindow {
                fn drop(&mut self) {
                    // SAFETY: destroys only the private-desktop test HWND on this thread.
                    let _ = unsafe { DestroyWindow(self.0) };
                }
            }

            // SAFETY: opt out only this fresh private-desktop test thread before creating HWNDs.
            assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });

            // SAFETY: visible only on the owned private test desktop.
            let win = OwnedWindow(unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("Initial Cached Title"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    40,
                    40,
                    480,
                    320,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            });

            let tracker = WindowTracker::new().unwrap();
            let tracked = tracker.track(win.0).unwrap();
            let win_id = tracked.id().value();

            let deadline = Instant::now() + Duration::from_secs(2);
            let desktop = loop {
                match tracker.discover() {
                    Ok(desktop) => break desktop,
                    Err(ControlError::StateChanged) if Instant::now() < deadline => {
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("private desktop discover failed: {error}"),
                }
            };
            let grant = native::desktop_windows::eligible(&tracker, &desktop, |_| false).unwrap();
            let catalog = Catalog::default();
            let obs = catalog
                .observe(desktop, Some(&grant), &HashSet::new())
                .unwrap();

            let mut cache = DirectoryInfoCache::default();
            let first = obs.directory_cached(&mut cache, 1).unwrap();
            assert_eq!(first[&win_id].title, "Initial Cached Title");

            // Mutate the live Win32 window title while re-running directory_cached
            // against the exact same Observation so MemberInfoKey is guaranteed
            // to hit the cache (simulating a synchronous title mutation before
            // EVENT_OBJECT_NAMECHANGE increments event_revision).
            // SAFETY: win.0 is our live private-desktop test window.
            unsafe {
                SetWindowTextW(win.0, w!("Live Updated Title")).unwrap();
            }

            let second = obs.directory_cached(&mut cache, 1).unwrap();
            assert_eq!(second[&win_id].title, "Live Updated Title");
        });
    }
}
