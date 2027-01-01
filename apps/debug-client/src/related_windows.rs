//! Connect-baseline auto-mapping for newly opened, restored, or actively
//! foreground-pulled remote windows, overlays, and transient popups.
//!
//! Policy:
//! - On connect (`ServerEvent::Windows`), snapshot all existing remote windows
//!   into `known` without auto-mapping them (they remain accessible in the
//!   Launcher and preview list; unexpected-disconnect reconnect restores
//!   previously mapped instances separately).
//! - After baseline is ready (even when 0 ordinary windows are mapped), any
//!   newly opened window, any hidden/minimized -> visible transition, or any
//!   baseline window actively pulled to foreground (displacing a still-visible,
//!   unminimized previous ordinary foreground window) auto-maps automatically.
//! - Win32 Z-order fallback when the previous foreground window closed, hid,
//!   or minimized is never auto-mapped.
use crate::core::{ClientCore, MAX_WINDOW_VIEWS, ViewAction};
use anyremote_session::{RetirementReason, ServerEvent, WindowInfo, WindowRole};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    time::Instant,
};

/// Stable per-application identity key used for the user's auto-map blacklist.
/// Prefers `app_group_id` (matching Windows taskbar grouping / AUMID / canonical
/// exe hash) and falls back to lowercased `app_name`.
pub fn auto_map_app_key(window: &WindowInfo) -> Option<String> {
    if let Some(group) = window
        .app_group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(group.to_owned());
    }
    window
        .app_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| format!("name:{}", name.to_ascii_lowercase()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KnownWindow {
    visible: bool,
    minimized: bool,
    foreground: bool,
}

impl KnownWindow {
    fn from_info(w: &WindowInfo) -> Self {
        Self {
            visible: w.visible,
            minimized: w.minimized,
            foreground: w.foreground,
        }
    }
}

fn is_ordinary_foreground_candidate(w: &WindowInfo) -> bool {
    w.role == WindowRole::Independent
        && !w.transient_popup
        && !w.floating_overlay
        && w.visible
        && !w.minimized
}

#[derive(Clone, Copy)]
struct Instance {
    app: u64,
    process: Option<(u32, u64)>,
}

impl Instance {
    fn of(w: &WindowInfo) -> Self {
        Self {
            app: w.app_id,
            process: w.process_start_time.map(|time| (w.process_id, time)),
        }
    }

    fn includes(self, w: &WindowInfo) -> bool {
        self.app == w.app_id || self.process.is_some_and(|p| Self::of(w).process == Some(p))
    }

    fn mapped(self, core: &ClientCore, except: Option<u64>) -> bool {
        core.retained.values().any(|a| {
            Some(a.id) != except
                && !core.closing_view(a.id)
                && core
                    .windows
                    .iter()
                    .any(|w| a.target.window_id() == Some(w.window_id) && self.includes(w))
        })
    }
}

struct Watch {
    instance: Instance,
    anchor: Option<Anchor>,
    // A hidden root can leave the directory and return with the same ID.
    seen: BTreeSet<u64>,
}

/// Physical client rectangles of one presented source, sampled before the
/// directory can retire it. A tear-out may replace the last root entirely.
#[derive(Clone, Copy)]
pub(crate) struct Anchor {
    pub source: [i32; 4],
    pub origin: [i32; 2],
    pub size: [u32; 2],
}

impl Anchor {
    fn project(self, client: [i32; 4]) -> Option<[i32; 2]> {
        let axis = |i: usize| {
            let span = i64::from(self.source[i + 2]) - i64::from(self.source[i]);
            if span <= 0 || self.size[i] == 0 {
                return None;
            }
            let offset = i64::from(client[i]) - i64::from(self.source[i]);
            let pixels = offset.checked_mul(i64::from(self.size[i]))?;
            i32::try_from(i64::from(self.origin[i]).checked_add(pixels / span)?).ok()
        };
        Some([axis(0)?, axis(1)?])
    }
}

#[derive(Default)]
pub(super) struct RelatedWindows {
    scope: Option<(u64, u64)>,
    workspace_displays: bool,
    workspace_origin: [i32; 2],
    twin_bounds: Vec<[i32; 4]>,
    baseline_ready: bool,
    known: HashMap<u64, KnownWindow>,
    /// Most recently observed foreground ordinary window ID. Intentionally
    /// retained across `WindowClosed` so when that window closes, hides, or
    /// minimizes, the next Win32 Z-order fallback window sees its predecessor
    /// is no longer visible/unminimized and is not falsely auto-mapped.
    last_foreground_ordinary: Option<u64>,
    /// Application keys (from [`auto_map_app_key`]) muted by the user from
    /// automatic mapping. Preserved across reconnects/generation changes.
    ignored_apps: BTreeSet<String>,
    foreground_born: BTreeSet<u64>,
    retried: BTreeSet<u64>,
    last_anchor: Option<Anchor>,
    watches: Vec<Watch>,
    pending: VecDeque<u64>,
    opening: Option<u64>,
}

impl RelatedWindows {
    pub fn remember_anchor(&mut self, source: &WindowInfo, anchor: Anchor) {
        self.last_anchor = Some(anchor);
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|w| w.instance.includes(source))
        {
            watch.anchor = Some(anchor);
        }
    }

    pub fn opening_origin(&self, window: &WindowInfo) -> Option<[i32; 2]> {
        if window.transient_popup {
            return None;
        }
        self.is_opening(Some(window.window_id)).then_some(())?;
        self.project_origin(window)
    }

    pub fn project_origin(&self, window: &WindowInfo) -> Option<[i32; 2]> {
        if window.transient_popup {
            return None;
        }
        if self.workspace_displays
            && (!window.floating_overlay
                || self.born_on_twin(window)
                || self.twin_bounds.is_empty())
        {
            return Some([
                window.geometry.client[0].saturating_sub(self.workspace_origin[0]),
                window.geometry.client[1].saturating_sub(self.workspace_origin[1]),
            ]);
        }
        if window.floating_overlay {
            return None;
        }
        let anchor = self
            .watches
            .iter()
            .find(|w| w.instance.includes(window))
            .and_then(|w| w.anchor)
            .or(self.last_anchor)?;
        anchor.project(window.geometry.client)
    }

    pub fn overlay_origin(
        &self,
        window: &WindowInfo,
        core: &ClientCore,
        local_work: [i32; 4],
        local_size: [u32; 2],
    ) -> [i32; 2] {
        if let Some(exact) = self.project_origin(window) {
            return exact;
        }
        let rect = window.geometry.window;
        let cx = i64::from(rect[0]) + (i64::from(rect[2]) - i64::from(rect[0])) / 2;
        let cy = i64::from(rect[1]) + (i64::from(rect[3]) - i64::from(rect[1])) / 2;
        let host_display = core
            .displays
            .iter()
            .find(|d| {
                cx >= i64::from(d.bounds[0])
                    && cx < i64::from(d.bounds[2])
                    && cy >= i64::from(d.bounds[1])
                    && cy < i64::from(d.bounds[3])
            })
            .or_else(|| core.displays.iter().find(|d| d.primary))
            .or_else(|| core.displays.first())
            .map(|d| d.bounds);
        if let Some(host_bounds) = host_display {
            project_overlay_origin(rect, host_bounds, local_work, local_size)
        } else {
            let [wl, wt, wr, wb] = local_work;
            let w = i32::try_from(local_size[0])
                .unwrap_or(wr - wl)
                .clamp(1, (wr - wl).max(1));
            let h = i32::try_from(local_size[1])
                .unwrap_or(wb - wt)
                .clamp(1, (wb - wt).max(1));
            [wl + (wr - wl - w) / 2, wt + (wb - wt - h) / 2]
        }
    }

    pub fn project_client_rect(&self, window_id: u64, client: [i32; 4]) -> Option<[i32; 4]> {
        let [origin_x, origin_y] = if self.workspace_displays {
            [
                client[0].saturating_sub(self.workspace_origin[0]),
                client[1].saturating_sub(self.workspace_origin[1]),
            ]
        } else {
            let anchor = self
                .watches
                .iter()
                .find(|w| w.seen.contains(&window_id))
                .and_then(|w| w.anchor)
                .or(self.last_anchor)?;
            anchor.project(client)?
        };
        let width = client[2].checked_sub(client[0])?;
        let height = client[3].checked_sub(client[1])?;
        Some([
            origin_x,
            origin_y,
            origin_x.checked_add(width)?,
            origin_y.checked_add(height)?,
        ])
    }

    pub fn is_opening(&self, id: Option<u64>) -> bool {
        self.opening.is_some() && self.opening == id
    }

    pub fn take_opening_foreground(&mut self, id: Option<u64>) -> bool {
        id.is_some_and(|wid| self.is_opening(Some(wid)) && self.foreground_born.remove(&wid))
    }

    pub fn expects(&self, id: u64) -> bool {
        self.opening == Some(id) || self.pending.contains(&id)
    }

    pub fn has_foreground_transition(&self, core: &ClientCore) -> bool {
        self.opening.is_some_and(|wid| {
            self.foreground_born.contains(&wid)
                || core
                    .windows
                    .iter()
                    .any(|w| w.window_id == wid && w.foreground)
        }) || self.pending.iter().any(|&wid| {
            self.foreground_born.contains(&wid)
                || core
                    .windows
                    .iter()
                    .any(|w| w.window_id == wid && w.foreground)
        })
    }

    fn sync(&mut self, core: &ClientCore) -> bool {
        let scope = core
            .connection_id
            .zip(core.windows_session())
            .filter(|(_, grant)| {
                grant.state == anyremote_session::WindowsSessionState::RemoteAllowed
                    && !core.is_desktop()
            })
            .map(|(id, grant)| (id, grant.generation));
        let twin_bounds = if core.workspace_displays
            && !core.exclusive_session
            && core.workspace_origin != [0, 0]
        {
            let [dx, dy] = core.workspace_origin;
            core.client_workspace_monitors
                .iter()
                .map(|m| {
                    [
                        m.bounds[0].saturating_add(dx),
                        m.bounds[1].saturating_add(dy),
                        m.bounds[2].saturating_add(dx),
                        m.bounds[3].saturating_add(dy),
                    ]
                })
                .collect()
        } else {
            Vec::new()
        };
        if self.scope != scope {
            let ignored_apps = std::mem::take(&mut self.ignored_apps);
            *self = Self {
                scope,
                workspace_displays: core.workspace_displays,
                workspace_origin: core.workspace_origin,
                twin_bounds,
                ignored_apps,
                ..Self::default()
            };
        } else {
            self.workspace_displays = core.workspace_displays;
            self.workspace_origin = core.workspace_origin;
            self.twin_bounds = twin_bounds;
        }
        if !core.remote_allowed() || core.switching.busy() {
            self.pending.clear();
            self.foreground_born.clear();
            self.retried.clear();
            self.opening = None;
            return false;
        }
        scope.is_some()
    }

    fn born_on_twin(&self, w: &WindowInfo) -> bool {
        window_in_bounds(&self.twin_bounds, w)
    }

    pub fn ignored_apps(&self) -> &BTreeSet<String> {
        &self.ignored_apps
    }

    pub fn set_ignored_apps(&mut self, core: &ClientCore, ignored: BTreeSet<String>) {
        self.ignored_apps = ignored;
        if self.ignored_apps.is_empty() {
            return;
        }
        let ignored_ref = &self.ignored_apps;
        self.pending.retain(|&id| {
            core.windows
                .iter()
                .find(|w| w.window_id == id)
                .is_none_or(|w| {
                    w.transient_popup
                        || auto_map_app_key(w).is_none_or(|key| !ignored_ref.contains(&key))
                })
        });
        self.foreground_born
            .retain(|&id| self.opening == Some(id) || self.pending.contains(&id));
    }

    fn is_ignored_for_auto_map(&self, w: &WindowInfo) -> bool {
        if w.transient_popup || self.ignored_apps.is_empty() {
            return false;
        }
        auto_map_app_key(w).is_some_and(|key| self.ignored_apps.contains(&key))
    }

    fn allowed_by_session_scope(&self, core: &ClientCore, w: &WindowInfo) -> bool {
        if self.is_ignored_for_auto_map(w) {
            return false;
        }
        if core.exclusive_session || w.transient_popup || w.floating_overlay {
            return true;
        }
        if self.watches.iter().any(|watch| watch.instance.includes(w)) {
            return true;
        }
        core.workspace_displays && !self.twin_bounds.is_empty() && self.born_on_twin(w)
    }

    fn enqueue(&mut self, window_id: u64) {
        if self.opening != Some(window_id)
            && !self.pending.contains(&window_id)
            && self.pending.len() < MAX_WINDOW_VIEWS
        {
            self.pending.push_back(window_id);
        }
    }

    fn seed_baseline(&mut self, windows: &[WindowInfo]) {
        for w in windows {
            if w.role != WindowRole::Independent {
                continue;
            }
            self.known.insert(w.window_id, KnownWindow::from_info(w));
            if is_ordinary_foreground_candidate(w) && w.foreground {
                self.last_foreground_ordinary = Some(w.window_id);
            }
        }
        self.baseline_ready = true;
    }

    fn already_mapped(core: &ClientCore, window_id: u64) -> bool {
        core.retained
            .values()
            .any(|a| a.target.window_id() == Some(window_id))
    }

    /// Returns `true` when baseline window `window` actively displaced the
    /// previous ordinary foreground window (still visible and unminimized),
    /// and `false` when `window` only received Win32 Z-order fallback because
    /// the previous foreground window closed, hid, or minimized, or regained
    /// focus after a popup/overlay dismissed.
    fn is_causal_foreground_pull(&self, core: &ClientCore, window: &WindowInfo) -> bool {
        if window.transient_popup || window.floating_overlay {
            return false;
        }
        let Some(prev_id) = self.last_foreground_ordinary else {
            return true;
        };
        if prev_id == window.window_id {
            return false;
        }
        core.windows
            .iter()
            .any(|w| w.window_id == prev_id && w.visible && !w.minimized)
    }

    /// Called only after the Host has attached this root. Subsequent native
    /// retirements do not end the watch: the application can briefly own no
    /// mapped HWND while recreating one. A deliberate last close ends it.
    #[cfg(test)]
    pub fn attached(&mut self, core: &ClientCore, w: &WindowInfo) {
        self.attached_with_resume(core, w, false);
    }

    pub fn attached_with_resume(&mut self, core: &ClientCore, w: &WindowInfo, _reopening: bool) {
        if !self.sync(core) || w.role != WindowRole::Independent {
            return;
        }
        if !self.baseline_ready {
            self.seed_baseline(&core.windows);
        }
        self.known.insert(w.window_id, KnownWindow::from_info(w));
        if is_ordinary_foreground_candidate(w) && w.foreground {
            self.last_foreground_ordinary = Some(w.window_id);
        }
        if w.floating_overlay || w.transient_popup {
            return;
        }
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w) || watch.seen.contains(&w.window_id))
        {
            watch.instance.app = w.app_id;
            watch.seen.insert(w.window_id);
            return;
        }
        if self.watches.len() == MAX_WINDOW_VIEWS {
            // Prefer live mappings when the user opens another instance.
            let Some(index) = self
                .watches
                .iter()
                .position(|watch| !watch.instance.mapped(core, None))
            else {
                return;
            };
            self.watches.remove(index);
        }
        let instance = Instance::of(w);
        let seen = core
            .windows
            .iter()
            .filter(|w| instance.includes(w))
            .map(|w| w.window_id)
            .collect();
        self.watches.push(Watch {
            instance,
            seen,
            anchor: None,
        });
    }

    fn observe_opened(&mut self, core: &ClientCore, w: &WindowInfo) {
        if w.role != WindowRole::Independent {
            return;
        }
        if !self.baseline_ready {
            self.seed_baseline(&core.windows);
        }
        self.known.insert(w.window_id, KnownWindow::from_info(w));
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w))
        {
            watch.seen.insert(w.window_id);
        }
        if is_ordinary_foreground_candidate(w) && w.foreground {
            self.last_foreground_ordinary = Some(w.window_id);
        }
        if Self::already_mapped(core, w.window_id) {
            return;
        }
        if !self.allowed_by_session_scope(core, w) {
            return;
        }
        if (w.transient_popup || w.foreground) && !w.no_activate {
            self.foreground_born.insert(w.window_id);
        }
        self.enqueue(w.window_id);
    }

    fn observe_changed(&mut self, core: &ClientCore, w: &WindowInfo) {
        if w.role != WindowRole::Independent {
            return;
        }
        if !self.baseline_ready {
            self.seed_baseline(&core.windows);
        }
        let prev = self.known.insert(w.window_id, KnownWindow::from_info(w));
        let became_visible =
            w.visible && !w.minimized && !prev.is_some_and(|p| p.visible && !p.minimized);
        let became_foreground =
            w.visible && !w.minimized && w.foreground && !prev.is_some_and(|p| p.foreground);
        let actively_pulled = became_foreground && self.is_causal_foreground_pull(core, w);

        if is_ordinary_foreground_candidate(w) && w.foreground {
            self.last_foreground_ordinary = Some(w.window_id);
        }

        if Self::already_mapped(core, w.window_id) {
            return;
        }
        let allow_retrigger = core.exclusive_session || w.transient_popup || w.floating_overlay;
        if allow_retrigger
            && (became_visible || actively_pulled)
            && self.allowed_by_session_scope(core, w)
        {
            if (w.transient_popup || w.foreground) && !w.no_activate {
                self.foreground_born.insert(w.window_id);
            }
            self.enqueue(w.window_id);
        } else if w.foreground && !w.no_activate && self.expects(w.window_id) {
            self.foreground_born.insert(w.window_id);
        }
    }

    pub fn on_desktop_ready(&mut self, core: &ClientCore, _resume_pending: bool, _now: Instant) {
        if !self.sync(core) {
            return;
        }
        if !self.baseline_ready {
            self.seed_baseline(&core.windows);
            return;
        }
        for w in &core.windows {
            if w.role != WindowRole::Independent {
                continue;
            }
            let was_known = self
                .known
                .insert(w.window_id, KnownWindow::from_info(w))
                .is_some();
            if is_ordinary_foreground_candidate(w) && w.foreground {
                self.last_foreground_ordinary = Some(w.window_id);
            }
            if was_known || !w.visible || w.minimized || Self::already_mapped(core, w.window_id) {
                continue;
            }
            // After a temporary desktop interruption (such as UAC), only auto-map
            // genuinely new foreground elevated windows, watched app windows, or
            // new floating overlays/popups. Absorb all other non-foreground
            // background windows into `known` so pre-existing unmapped desktop
            // windows can never burst open all at once after UAC closes.
            let watched = self.watches.iter().any(|watch| watch.instance.includes(w));
            let new_foreground = w.foreground && !w.transient_popup;
            if (w.floating_overlay || w.transient_popup || watched || new_foreground)
                && self.allowed_by_session_scope(core, w)
            {
                if (w.transient_popup || w.foreground) && !w.no_activate {
                    self.foreground_born.insert(w.window_id);
                }
                self.enqueue(w.window_id);
            }
        }
    }

    #[cfg(test)]
    pub fn observe(&mut self, core: &ClientCore, event: &ServerEvent) {
        self.observe_with_resume(core, event, false, Instant::now());
    }

    pub fn observe_with_resume(
        &mut self,
        core: &ClientCore,
        event: &ServerEvent,
        _resume_pending: bool,
        _now: Instant,
    ) {
        if !self.sync(core) {
            return;
        }
        match event {
            ServerEvent::Windows { windows, .. } => {
                if !self.baseline_ready {
                    self.seed_baseline(windows);
                } else {
                    for w in windows {
                        if w.role != WindowRole::Independent {
                            continue;
                        }
                        self.known.insert(w.window_id, KnownWindow::from_info(w));
                        if is_ordinary_foreground_candidate(w) && w.foreground {
                            self.last_foreground_ordinary = Some(w.window_id);
                        }
                    }
                }
            }
            ServerEvent::WindowOpened { window } => self.observe_opened(core, window),
            ServerEvent::WindowChanged { window, .. } => self.observe_changed(core, window),
            ServerEvent::WindowClosed { window_id } => {
                self.pending.retain(|id| id != window_id);
                self.known.remove(window_id);
                self.foreground_born.remove(window_id);
                self.retried.remove(window_id);
            }
            ServerEvent::Error { request_id, .. } => {
                if let Some(window_id) = core.pending_native_open(request_id.get())
                    && self.can_retry_live_window(core, window_id)
                    && self.retried.insert(window_id)
                {
                    if self.opening == Some(window_id) {
                        self.opening = None;
                    }
                    self.enqueue(window_id);
                }
            }
            ServerEvent::AttachmentRetired {
                attachment,
                reason: RetirementReason::Failure(_),
                ..
            } => {
                if let Some(window_id) = core
                    .retained
                    .get(attachment)
                    .and_then(|a| a.target.window_id())
                    && self.can_retry_live_window(core, window_id)
                    && self.retried.insert(window_id)
                {
                    if self.opening == Some(window_id) {
                        self.opening = None;
                    }
                    self.enqueue(window_id);
                }
            }
            _ => {}
        }
    }

    fn can_retry_live_window(&self, core: &ClientCore, window_id: u64) -> bool {
        core.windows.iter().any(|w| {
            w.window_id == window_id
                && w.role == WindowRole::Independent
                && w.visible
                && !w.minimized
                && self.allowed_by_session_scope(core, w)
        })
    }

    pub fn closing(&mut self, core: &ClientCore, attachment: u64) {
        let source = core.retained.get(&attachment).and_then(|a| {
            core.windows
                .iter()
                .find(|w| a.target.window_id() == Some(w.window_id))
        });
        let Some(source) = source else {
            return;
        };
        self.pending.retain(|id| *id != source.window_id);
        self.foreground_born.remove(&source.window_id);
        if source.floating_overlay || source.transient_popup {
            return;
        }
        self.watches.retain(|watch| {
            !watch.instance.includes(source) || watch.instance.mapped(core, Some(attachment))
        });
    }

    #[cfg(test)]
    pub fn advance(&mut self, core: &mut ClientCore, now: Instant) -> anyhow::Result<()> {
        self.advance_with_drag(core, false, now)
    }

    pub fn advance_with_drag(
        &mut self,
        core: &mut ClientCore,
        drag_active: bool,
        now: Instant,
    ) -> anyhow::Result<()> {
        if !self.sync(core) || core.view_transition() || core.releasing_view() {
            return Ok(());
        }
        self.opening = None;
        if core.retained.len() >= MAX_WINDOW_VIEWS {
            self.pending.clear();
        }
        let watches = &self.watches;
        let twin_bounds = &self.twin_bounds;
        let ignored_apps = &self.ignored_apps;
        let exclusive = core.exclusive_session;
        let workspace_displays = core.workspace_displays;
        let mut next = None;
        self.pending.retain(|&id| {
            let Some(w) = core.windows.iter().find(|w| w.window_id == id) else {
                return false;
            };
            let ignored = !w.transient_popup
                && !ignored_apps.is_empty()
                && auto_map_app_key(w).is_some_and(|key| ignored_apps.contains(&key));
            let watched = watches.iter().any(|watch| watch.instance.includes(w));
            let in_scope = !ignored
                && (exclusive
                    || w.transient_popup
                    || w.floating_overlay
                    || watched
                    || (workspace_displays
                        && !twin_bounds.is_empty()
                        && window_in_bounds(twin_bounds, w)));
            if w.role != WindowRole::Independent
                || !in_scope
                || core
                    .retained
                    .values()
                    .any(|a| a.target.window_id() == Some(id))
            {
                return false;
            }
            if next.is_none()
                && w.visible
                && !w.minimized
                && (!drag_active || watched || w.transient_popup || w.floating_overlay)
            {
                next = Some(id);
                return false;
            }
            true
        });
        if let Some(id) = next {
            core.request_native_view(ViewAction::OpenWindow(id), now)?;
            self.opening = Some(id);
        }
        self.foreground_born
            .retain(|&id| self.opening == Some(id) || self.pending.contains(&id));
        Ok(())
    }
}

fn window_in_bounds(bounds: &[[i32; 4]], w: &WindowInfo) -> bool {
    let r = w.geometry.window;
    if r[2] <= r[0] || r[3] <= r[1] {
        return false;
    }
    let cx = i64::from(r[0]) + (i64::from(r[2]) - i64::from(r[0])) / 2;
    let cy = i64::from(r[1]) + (i64::from(r[3]) - i64::from(r[1])) / 2;
    bounds.iter().any(|b| {
        cx >= i64::from(b[0])
            && cx < i64::from(b[2])
            && cy >= i64::from(b[1])
            && cy < i64::from(b[3])
    })
}

/// Projects a floating overlay's position from its host display bounds onto the
/// local monitor work area while preserving screen-edge anchoring (e.g.
/// bottom-right SSH prompts stay bottom-right, centered unlock popups stay centered).
pub(crate) fn project_overlay_origin(
    window_rect: [i32; 4],
    host_display: [i32; 4],
    local_work: [i32; 4],
    local_size: [u32; 2],
) -> [i32; 2] {
    let [wl, wt, wr, wb] = local_work;
    let lw = (wr - wl).max(1);
    let lh = (wb - wt).max(1);
    let w = i32::try_from(local_size[0]).unwrap_or(lw).clamp(1, lw);
    let h = i32::try_from(local_size[1]).unwrap_or(lh).clamp(1, lh);
    let hw = (i64::from(host_display[2]) - i64::from(host_display[0])).max(1);
    let hh = (i64::from(host_display[3]) - i64::from(host_display[1])).max(1);
    let ow = (i64::from(window_rect[2]) - i64::from(window_rect[0])).clamp(1, hw);
    let oh = (i64::from(window_rect[3]) - i64::from(window_rect[1])).clamp(1, hh);
    let map_axis = |win_start: i32,
                    win_span: i64,
                    host_start: i32,
                    host_span: i64,
                    loc_start: i32,
                    loc_span: i32,
                    loc_size: i32| {
        let host_slack = (host_span - win_span).max(0);
        let loc_slack = i64::from((loc_span - loc_size).max(0));
        if host_slack == 0 || loc_slack == 0 {
            return loc_start;
        }
        let offset = (i64::from(win_start) - i64::from(host_start)).clamp(0, host_slack);
        let mapped = (offset * loc_slack + host_slack / 2) / host_slack;
        loc_start.saturating_add(mapped as i32)
    };
    let x =
        map_axis(window_rect[0], ow, host_display[0], hw, wl, lw, w).clamp(wl, (wr - w).max(wl));
    let y =
        map_axis(window_rect[1], oh, host_display[1], hh, wt, lh, h).clamp(wt, (wb - h).max(wt));
    [x, y]
}

#[cfg(test)]
mod placement_tests {
    use super::{Anchor, RelatedWindows, project_overlay_origin};
    use crate::core::ClientCore;
    use anyremote_session::{
        InputDesktopState, RequestId, ServerEvent, WindowsSessionInfo, WindowsSessionState,
    };
    use std::time::Instant;

    #[test]
    fn project_a_related_client_from_its_source_pixels_to_the_local_monitor() {
        let anchor = Anchor {
            source: [182, 182, 1295, 809],
            origin: [403, 199],
            size: [1113, 627],
        };
        assert_eq!(anchor.project([0, 0, 1113, 627]), Some([221, 17]));
        let scaled = Anchor {
            source: [-1000, 300, 0, 1100],
            origin: [50, -60],
            size: [1500, 1200],
        };
        assert_eq!(scaled.project([-1330, 460, -330, 1260]), Some([-445, 180]));
        assert_eq!(scaled.project([i32::MAX, 0, i32::MAX, 1]), None);
    }

    #[test]
    fn overlay_origin_preserves_corner_and_center_anchoring_across_resolutions() {
        // Bottom-right SSH prompt on 1920x1080 projected onto 2880x1860 work area.
        let br = project_overlay_origin(
            [1544, 875, 1904, 1016],
            [0, 0, 1920, 1080],
            [0, 0, 2880, 1860],
            [540, 212],
        );
        assert!(
            br[0] > 2280 && br[0] + 540 <= 2880,
            "expected bottom-right X, got {br:?}"
        );
        assert!(
            br[1] > 1520 && br[1] + 212 <= 1860,
            "expected bottom-right Y, got {br:?}"
        );
        // Centered password prompt stays centered.
        let center = project_overlay_origin(
            [760, 390, 1160, 690],
            [0, 0, 1920, 1080],
            [0, 0, 2880, 1860],
            [600, 450],
        );
        assert_eq!(center, [1140, 705]);
    }

    #[test]
    fn standalone_floating_overlays_auto_map_only_when_newly_opened() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: false,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                transfer_compression: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        let mut pre_existing = crate::test_support::window(false, 1);
        pre_existing.window_id = 101;
        pre_existing.floating_overlay = true;
        pre_existing.no_activate = true;

        let mut related = RelatedWindows::default();
        let initial_list = ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: vec![pre_existing.clone()],
        };
        related.observe(&core, &initial_list);
        core.server(initial_list, now).unwrap();
        assert!(
            !related.expects(101),
            "pre-existing overlay must not ambush on connect"
        );

        // Newly appearing Monoid-style overlay auto-maps without setting foreground_born.
        let mut ssh_overlay = crate::test_support::window(false, 2);
        ssh_overlay.window_id = 202;
        ssh_overlay.floating_overlay = true;
        ssh_overlay.no_activate = true;
        let open_ssh = ServerEvent::WindowOpened {
            window: ssh_overlay.clone(),
        };
        related.observe(&core, &open_ssh);
        core.server(open_ssh, now).unwrap();
        assert!(related.expects(202));
        related.advance(&mut core, now).unwrap();
        assert!(related.is_opening(Some(202)));
        assert!(!related.take_opening_foreground(Some(202)));

        // Closing and re-opening the same overlay ID auto-maps again cleanly.
        let close_ssh = ServerEvent::WindowClosed { window_id: 202 };
        related.observe(&core, &close_ssh);
        core.server(close_ssh, now).unwrap();
        let reopen_ssh = ServerEvent::WindowOpened {
            window: ssh_overlay,
        };
        related.observe(&core, &reopen_ssh);
        assert!(related.expects(202));
    }

    #[test]
    fn on_desktop_ready_absorbs_unmapped_background_windows_while_mapping_new_foreground() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: true,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                transfer_compression: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::Displays {
                request_id: RequestId::new(1).unwrap(),
                displays: vec![anyremote_session::DisplayInfo {
                    display_id: 1,
                    name: "primary".into(),
                    revision: 1,
                    bounds: [0, 0, 1920, 1080],
                    dpi: 96,
                    primary: true,
                }],
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        let mut mapped = crate::test_support::window(true, 1);
        mapped.window_id = 10;
        mapped.app_id = 1;
        core.server(
            ServerEvent::Windows {
                request_id: RequestId::new(2).unwrap(),
                windows: vec![mapped.clone()],
            },
            now,
        )
        .unwrap();
        core.retained.insert(
            1,
            anyremote_session::Attachment {
                id: 1,
                connection_id: 1,
                target: anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            },
        );
        let mut related = RelatedWindows::default();
        related.attached(&core, &mapped);

        // Simulate post-UAC catalog containing 2 unmapped background windows plus
        // 1 newly elevated foreground window.
        let mut bg1 = crate::test_support::window(false, 2);
        bg1.window_id = 20;
        bg1.app_id = 2;
        bg1.foreground = false;
        let mut bg2 = crate::test_support::window(false, 3);
        bg2.window_id = 30;
        bg2.app_id = 3;
        bg2.foreground = false;
        let mut elevated = crate::test_support::window(true, 4);
        elevated.window_id = 40;
        elevated.app_id = 4;
        elevated.foreground = true;

        core.windows = vec![mapped, bg1, bg2, elevated];
        related.on_desktop_ready(&core, true, now);

        assert!(
            !related.expects(20),
            "background window 20 must be absorbed, not burst-mapped"
        );
        assert!(
            !related.expects(30),
            "background window 30 must be absorbed, not burst-mapped"
        );
        assert!(
            related.expects(40),
            "newly elevated foreground window 40 must auto-map"
        );
    }

    #[test]
    fn connect_baseline_distinguishes_causal_foreground_pull_from_win32_fallback() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: true,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                transfer_compression: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        // Pre-existing windows at connect: A (foreground), B (visible background),
        // C (minimized background). Zero windows are mapped initially.
        let mut win_a = crate::test_support::window(true, 1);
        win_a.window_id = 10;
        win_a.app_id = 1;
        let mut win_b = crate::test_support::window(false, 2);
        win_b.window_id = 20;
        win_b.app_id = 2;
        let mut win_c = crate::test_support::window(false, 3);
        win_c.window_id = 30;
        win_c.app_id = 3;
        win_c.minimized = true;

        let mut related = RelatedWindows::default();
        let initial = ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: vec![win_a.clone(), win_b.clone(), win_c.clone()],
        };
        related.observe(&core, &initial);
        core.server(initial, now).unwrap();
        assert!(!related.expects(10));
        assert!(!related.expects(20));
        assert!(!related.expects(30));

        // 1. Newly opened transient tray popup auto-maps immediately even with 0 mapped windows!
        let mut tray_menu = crate::test_support::window(false, 4);
        tray_menu.window_id = 40;
        tray_menu.app_id = 4;
        tray_menu.transient_popup = true;
        tray_menu.popup_anchor_remote = Some([1800, 1050]);
        let open_menu = ServerEvent::WindowOpened {
            window: tray_menu.clone(),
        };
        related.observe(&core, &open_menu);
        core.server(open_menu, now).unwrap();
        assert!(related.expects(40));

        // Dismissing tray menu restores foreground to A (the same prior ordinary fg) -> NOT auto-mapped!
        let close_menu = ServerEvent::WindowClosed { window_id: 40 };
        related.observe(&core, &close_menu);
        core.server(close_menu, now).unwrap();
        let mut win_a_unfg = win_a.clone();
        win_a_unfg.foreground = false;
        let a_unfg = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_a_unfg,
        };
        related.observe(&core, &a_unfg);
        core.server(a_unfg, now).unwrap();
        let a_refg = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_a.clone(),
        };
        related.observe(&core, &a_refg);
        core.server(a_refg, now).unwrap();
        assert!(
            !related.expects(10),
            "regaining foreground after popup dismiss must not auto-map baseline window A"
        );

        // 2. Causal pull: A is STILL visible & unminimized, yet B actively becomes foreground -> AUTO-MAP B!
        let mut win_b_fg = win_b.clone();
        win_b_fg.foreground = true;
        let b_pulled = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_b_fg.clone(),
        };
        related.observe(&core, &b_pulled);
        core.server(b_pulled, now).unwrap();
        assert!(
            related.expects(20),
            "actively pulled baseline window B displacing live visible A must auto-map"
        );
        // Simulate B opening and finishing pending queue.
        related.advance(&mut core, now).unwrap();
        assert!(related.is_opening(Some(20)));

        // 3. Win32 fallback on close: B closes -> A gets fallback foreground -> NOT auto-mapped!
        let close_b = ServerEvent::WindowClosed { window_id: 20 };
        related.observe(&core, &close_b);
        core.server(close_b, now).unwrap();
        let mut win_a_fallback = win_a.clone();
        win_a_fallback.foreground = true;
        let a_fallback = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_a_fallback.clone(),
        };
        related.observe(&core, &a_fallback);
        core.server(a_fallback, now).unwrap();
        assert!(
            !related.expects(10),
            "Win32 Z-order fallback to A after B closed must NOT auto-map A"
        );

        // 4. Win32 fallback on minimize: A minimizes -> D (visible baseline) gets fallback fg -> NOT auto-mapped!
        let mut win_d = crate::test_support::window(false, 5);
        win_d.window_id = 50;
        win_d.app_id = 5;
        // Inject D into baseline via Windows resync.
        let resync = ServerEvent::Windows {
            request_id: RequestId::new(2).unwrap(),
            windows: vec![win_a_fallback.clone(), win_c.clone(), win_d.clone()],
        };
        related.observe(&core, &resync);
        core.server(resync, now).unwrap();
        let mut win_a_min = win_a_fallback.clone();
        win_a_min.minimized = true;
        win_a_min.foreground = false;
        let a_min = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_a_min,
        };
        related.observe(&core, &a_min);
        core.server(a_min, now).unwrap();
        let mut win_d_fg = win_d.clone();
        win_d_fg.foreground = true;
        let d_fallback = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_d_fg,
        };
        related.observe(&core, &d_fallback);
        core.server(d_fallback, now).unwrap();
        assert!(
            !related.expects(50),
            "Win32 Z-order fallback to D after A minimized must NOT auto-map D"
        );

        // 5. Minimized baseline window C restores -> AUTO-MAP C!
        let mut win_c_restored = win_c.clone();
        win_c_restored.minimized = false;
        win_c_restored.foreground = true;
        let c_restored = ServerEvent::WindowChanged {
            root_translation: None,
            window: win_c_restored,
        };
        related.observe(&core, &c_restored);
        core.server(c_restored, now).unwrap();
        assert!(
            related.expects(30),
            "restoring minimized baseline window C must auto-map"
        );

        // 6. Auto-map blacklist suppresses new/overlay windows for ignored apps
        //    while still allowing explicit user-triggered transient tray popups.
        let mut ignored = std::collections::BTreeSet::new();
        ignored.insert("grp-noisy".to_owned());
        related.set_ignored_apps(&core, ignored);

        let mut noisy_popup = crate::test_support::window(false, 6);
        noisy_popup.window_id = 60;
        noisy_popup.app_id = 6;
        noisy_popup.app_group_id = Some("grp-noisy".into());
        noisy_popup.floating_overlay = true;
        let open_noisy = ServerEvent::WindowOpened {
            window: noisy_popup,
        };
        related.observe(&core, &open_noisy);
        core.server(open_noisy, now).unwrap();
        assert!(
            !related.expects(60),
            "blacklisted app floating overlay must not auto-map"
        );

        let mut noisy_tray_menu = crate::test_support::window(false, 7);
        noisy_tray_menu.window_id = 61;
        noisy_tray_menu.app_id = 6;
        noisy_tray_menu.app_group_id = Some("grp-noisy".into());
        noisy_tray_menu.transient_popup = true;
        let open_tray = ServerEvent::WindowOpened {
            window: noisy_tray_menu,
        };
        related.observe(&core, &open_tray);
        core.server(open_tray, now).unwrap();
        assert!(
            related.expects(61),
            "explicit user-triggered tray menu must still open for blacklisted app"
        );
    }

    #[test]
    fn transient_popup_never_uses_related_windows_opening_origin() {
        let mut related = RelatedWindows {
            workspace_displays: true,
            workspace_origin: [0, 0],
            opening: Some(80),
            ..Default::default()
        };

        let mut ordinary = crate::test_support::window(false, 8);
        ordinary.window_id = 80;
        ordinary.app_id = 8;
        ordinary.geometry.client = [1800, 1400, 2380, 1816];
        assert_eq!(related.opening_origin(&ordinary), Some([1800, 1400]));
        assert_eq!(related.project_origin(&ordinary), Some([1800, 1400]));

        let mut tray_menu = ordinary.clone();
        tray_menu.transient_popup = true;
        tray_menu.popup_anchor_remote = Some([2076, 1872]);
        assert_eq!(related.opening_origin(&tray_menu), None);
        assert_eq!(related.project_origin(&tray_menu), None);

        related.opening = None;
    }

    #[test]
    fn has_foreground_transition_detects_queued_or_opening_wizard_successor() {
        let now = Instant::now();
        let mut core = ClientCore::new(None);
        core.connect(1).unwrap();
        core.on_connected();
        core.server(
            ServerEvent::Welcome {
                version: anyremote_session::PROTOCOL_VERSION,
                session_id: 1,
                connection_id: 1,
                window_close: true,
                window_mode_control: true,
                desktop_text: false,
                mapped_pointer_gestures: false,
                mapped_window_layout: true,
                workspace_displays: false,
                workspace_launch: false,
                exclusive_session: true,
                tray_icons: true,
                hover_pointer: true,
                cursor_shape: true,
                clipboard_exchange: false,
                clipboard_sync: false,
                transfer_compression: false,
                notifications: false,
                media_controls: false,
                window_occlusion: false,
                video_config: false,
                tray_audio: false,
                pointer_input: false,
                client_telemetry: false,
                client_identity: false,
                video_codecs: Vec::new(),
                host_version: None,
                host_build: None,
                app_audio: false,
                app_audio_opus10: false,
                session_audio: false,
                microphone: false,
                microphone_session: false,
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::WindowsSessionChanged {
                status: WindowsSessionInfo {
                    windows_session_id: 1,
                    session_identity: "0".repeat(64),
                    state: WindowsSessionState::RemoteAllowed,
                    revision: 1,
                    generation: 1,
                    reason: None,
                    cleanup: anyremote_session::CleanupResult::Complete,
                },
            },
            now,
        )
        .unwrap();
        core.server(
            ServerEvent::InputDesktopChanged {
                revision: 1,
                state: InputDesktopState::DefaultActive,
            },
            now,
        )
        .unwrap();
        core.server(ServerEvent::InputDesktopReady { revision: 1 }, now)
            .unwrap();

        let mut page1 = crate::test_support::window(true, 10);
        page1.window_id = 100;
        page1.app_id = 10;
        let mut related = RelatedWindows::default();
        let initial = ServerEvent::Windows {
            request_id: RequestId::new(1).unwrap(),
            windows: vec![page1.clone()],
        };
        related.observe(&core, &initial);
        core.server(initial, now).unwrap();
        related.attached(&core, &page1);
        assert!(!related.has_foreground_transition(&core));

        // Installer wizard replaces Page 1 with foreground Page 2.
        let mut page2 = crate::test_support::window(true, 10);
        page2.window_id = 101;
        page2.app_id = 10;
        let opened = ServerEvent::WindowOpened {
            window: page2.clone(),
        };
        related.observe(&core, &opened);
        core.server(opened, now).unwrap();
        assert!(
            related.has_foreground_transition(&core),
            "queued foreground successor window must signal active foreground transition"
        );

        // Once Page 2 is opened & its foreground-born flag consumed, transition ends.
        related.advance(&mut core, now).unwrap();
        assert!(related.is_opening(Some(101)));
        assert!(related.has_foreground_transition(&core));
        assert!(related.take_opening_foreground(Some(101)));
        let open_req_id = core
            .take_effects()
            .into_iter()
            .find_map(|effect| match effect {
                crate::core::Effect::Control(req) => Some(req.id),
                _ => None,
            })
            .expect("OpenWindow request emitted");
        core.server(
            ServerEvent::Attached {
                request_id: open_req_id,
                attachment: anyremote_session::Attachment {
                    id: 2,
                    connection_id: 1,
                    target: anyremote_session::ViewTarget::Window {
                        app_id: 10,
                        window_id: 101,
                    },
                },
                selected: false,
                view: anyremote_session::ViewInfo::Window(page2.clone()),
            },
            now,
        )
        .unwrap();
        related.opening = None;
        let mut page2_bg = page2;
        page2_bg.foreground = false;
        core.windows = vec![page2_bg];
        assert!(!related.has_foreground_transition(&core));

        // Stale foreground_born IDs not in `opening` or `pending` (e.g. ignored or dropped
        // out of scope) must never latch `has_foreground_transition` true and get pruned.
        related.foreground_born.insert(999);
        assert!(!related.has_foreground_transition(&core));
        related.advance(&mut core, now).unwrap();
        assert!(!related.foreground_born.contains(&999));
    }
}
