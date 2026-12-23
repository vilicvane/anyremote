//! Follow new independent roots of mapped application instances. The directory
//! describes relationships; an ordinary authorized Attach grants each view.
use crate::core::{ClientCore, MAX_WINDOW_VIEWS, ViewAction};
use anyremote_session::{RetirementReason, ServerEvent, WindowInfo, WindowRole};
use std::{
    collections::{BTreeSet, VecDeque},
    time::{Duration, Instant},
};

const SOURCE_CLOSE_FOLLOW_GRACE: Duration = Duration::from_secs(2);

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
    desktop_active: bool,
    desktop_grace_until: Option<Instant>,
    desktop_seen: BTreeSet<u64>,
    twin_seen: BTreeSet<u64>,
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
        self.is_opening(Some(window.window_id)).then_some(())?;
        self.project_origin(window)
    }

    pub fn project_origin(&self, window: &WindowInfo) -> Option<[i32; 2]> {
        if self.workspace_displays {
            return Some([
                window.geometry.client[0].saturating_sub(self.workspace_origin[0]),
                window.geometry.client[1].saturating_sub(self.workspace_origin[1]),
            ]);
        }
        let anchor = self
            .watches
            .iter()
            .find(|w| w.instance.includes(window))
            .and_then(|w| w.anchor)
            .or(self.last_anchor)?;
        anchor.project(window.geometry.client)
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
            *self = Self {
                scope,
                workspace_displays: core.workspace_displays,
                workspace_origin: core.workspace_origin,
                twin_bounds,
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

    fn twin_following(&self, core: &ClientCore, resume_pending: bool, now: Instant) -> bool {
        !core.exclusive_session
            && core.workspace_displays
            && !self.twin_bounds.is_empty()
            && (resume_pending
                || core.retained.keys().any(|&id| !core.closing_view(id))
                || self.desktop_grace_until.is_some_and(|until| now < until))
    }

    fn born_on_twin(&self, w: &WindowInfo) -> bool {
        window_in_bounds(&self.twin_bounds, w)
    }

    fn desktop_following(&self, core: &ClientCore, resume_pending: bool, now: Instant) -> bool {
        core.exclusive_session
            && !core.displays.is_empty()
            && self.desktop_active
            && (resume_pending
                || core.retained.keys().any(|&id| !core.closing_view(id))
                || self.desktop_grace_until.is_some_and(|until| now < until))
    }

    fn enqueue(&mut self, window_id: u64) {
        if self.opening != Some(window_id)
            && !self.pending.contains(&window_id)
            && self.pending.len() < MAX_WINDOW_VIEWS
        {
            self.pending.push_back(window_id);
        }
    }

    /// Called only after the Host has attached this root. Subsequent native
    /// retirements do not end the watch: the application can briefly own no
    /// mapped HWND while recreating one. A deliberate last close ends it.
    #[cfg(test)]
    pub fn attached(&mut self, core: &ClientCore, w: &WindowInfo) {
        self.attached_with_resume(core, w, false);
    }

    pub fn attached_with_resume(&mut self, core: &ClientCore, w: &WindowInfo, reopening: bool) {
        if !self.sync(core) || w.role != WindowRole::Independent {
            return;
        }
        if core.retained.len() == 1 && !reopening && !self.is_opening(Some(w.window_id)) {
            self.watches.clear();
            self.pending.clear();
            self.desktop_seen.clear();
            self.twin_seen.clear();
            self.foreground_born.clear();
            self.retried.clear();
            self.desktop_active = false;
            self.desktop_grace_until = None;
        }
        if core.exclusive_session && !core.displays.is_empty() {
            if !self.desktop_active {
                self.desktop_seen = core.windows.iter().map(|win| win.window_id).collect();
                self.desktop_active = true;
            }
            self.desktop_seen.insert(w.window_id);
            self.desktop_grace_until = None;
        } else if core.workspace_displays {
            if self.twin_seen.is_empty() {
                self.twin_seen = core.windows.iter().map(|win| win.window_id).collect();
            }
            self.twin_seen.insert(w.window_id);
            self.desktop_grace_until = None;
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

    /// Queue an existing unmapped independent window that just acquired remote
    /// foreground while the user was interacting with a mapped window (for
    /// example, double-clicking a `.txt` file in Explorer handing off to an
    /// already-running background Notepad instance).
    pub fn queue_activated(
        &mut self,
        core: &ClientCore,
        window: &WindowInfo,
        now: Instant,
    ) -> bool {
        if !self.sync(core)
            || !self.desktop_following(core, false, now)
            || window.role != WindowRole::Independent
            || window.transient_popup
            || !window.visible
            || window.minimized
            || core
                .retained
                .values()
                .any(|a| a.target.window_id() == Some(window.window_id))
        {
            return false;
        }
        self.desktop_seen.insert(window.window_id);
        self.foreground_born.insert(window.window_id);
        self.enqueue(window.window_id);
        self.expects(window.window_id)
    }

    fn observe_root(&mut self, w: &WindowInfo, desktop_following: bool, twin_following: bool) {
        let mut matched = false;
        if let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w))
        {
            matched = watch.seen.insert(w.window_id);
        }
        if desktop_following {
            matched |= self.desktop_seen.insert(w.window_id);
        } else if twin_following && self.twin_seen.insert(w.window_id) && self.born_on_twin(w) {
            matched = true;
        }
        if matched && w.role == WindowRole::Independent && !w.transient_popup {
            if w.foreground {
                self.foreground_born.insert(w.window_id);
            }
            self.enqueue(w.window_id);
        }
    }

    pub fn on_desktop_ready(&mut self, core: &ClientCore, resume_pending: bool, now: Instant) {
        if !self.sync(core) || (self.watches.is_empty() && !self.desktop_active) {
            return;
        }
        if self.desktop_active && resume_pending {
            self.desktop_grace_until = Some(now + SOURCE_CLOSE_FOLLOW_GRACE);
        }
        let desktop_following = self.desktop_following(core, resume_pending, now);
        let twin_following = self.twin_following(core, resume_pending, now);
        for w in &core.windows {
            self.observe_root(w, desktop_following, twin_following);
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
        resume_pending: bool,
        now: Instant,
    ) {
        if !self.sync(core) || (self.watches.is_empty() && !self.desktop_active) {
            return;
        }
        if core.exclusive_session
            && let ServerEvent::Displays { displays, .. } = event
            && !displays.is_empty()
            && !self.desktop_active
            && (resume_pending || core.retained.keys().any(|&id| !core.closing_view(id)))
        {
            self.desktop_seen = core.windows.iter().map(|win| win.window_id).collect();
            self.desktop_active = true;
            self.desktop_grace_until = None;
        }
        if let ServerEvent::AttachmentRetired {
            attachment,
            reason: RetirementReason::SourceClosed,
            ..
        } = event
            && self.desktop_active
            && !core
                .retained
                .keys()
                .any(|&id| id != *attachment && !core.closing_view(id))
        {
            self.desktop_grace_until = Some(now + SOURCE_CLOSE_FOLLOW_GRACE);
        }
        let desktop_following = self.desktop_following(core, resume_pending, now);
        let twin_following = self.twin_following(core, resume_pending, now);
        match event {
            ServerEvent::WindowOpened { window } => {
                self.observe_root(window, desktop_following, twin_following)
            }
            ServerEvent::WindowChanged { window, .. } => {
                if window.foreground && self.expects(window.window_id) {
                    self.foreground_born.insert(window.window_id);
                }
            }
            ServerEvent::Windows { windows, .. } => {
                for w in windows {
                    self.observe_root(w, desktop_following, twin_following);
                }
            }
            ServerEvent::WindowClosed { window_id } => {
                self.pending.retain(|id| id != window_id);
                self.foreground_born.remove(window_id);
                self.retried.remove(window_id);
            }
            ServerEvent::Error { request_id, .. } => {
                if let Some(window_id) = core.pending_native_open(request_id.get())
                    && self.can_retry_live_window(
                        core,
                        window_id,
                        desktop_following,
                        twin_following,
                    )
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
                    && self.can_retry_live_window(
                        core,
                        window_id,
                        desktop_following,
                        twin_following,
                    )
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

    fn can_retry_live_window(
        &self,
        core: &ClientCore,
        window_id: u64,
        desktop_following: bool,
        twin_following: bool,
    ) -> bool {
        core.windows.iter().any(|w| {
            w.window_id == window_id
                && w.role == WindowRole::Independent
                && w.visible
                && !w.minimized
                && (desktop_following
                    || (twin_following && self.born_on_twin(w))
                    || self.watches.iter().any(|watch| watch.instance.includes(w)))
        })
    }

    pub fn closing(&mut self, core: &ClientCore, attachment: u64) {
        let has_other_live = core
            .retained
            .keys()
            .any(|&id| id != attachment && !core.closing_view(id));
        if !has_other_live {
            self.desktop_active = false;
            self.desktop_grace_until = None;
            self.desktop_seen.clear();
            self.twin_seen.clear();
            self.retried.clear();
            self.pending.clear();
        }
        let Some(source) = core.retained.get(&attachment).and_then(|a| {
            core.windows
                .iter()
                .find(|w| a.target.window_id() == Some(w.window_id))
        }) else {
            return;
        };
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
        let desktop_following = !drag_active && self.desktop_following(core, false, now);
        let twin_following = !drag_active && self.twin_following(core, false, now);
        let twin_bounds = &self.twin_bounds;
        let watches = &self.watches;
        let mut next = None;
        self.pending.retain(|&id| {
            let Some(w) = core.windows.iter().find(|w| w.window_id == id) else {
                return false;
            };
            let watched = watches.iter().any(|watch| watch.instance.includes(w));
            let on_twin = twin_following && window_in_bounds(twin_bounds, w);
            if w.role != WindowRole::Independent
                || (!desktop_following && !on_twin && !watched && !drag_active)
                || core
                    .retained
                    .values()
                    .any(|a| a.target.window_id() == Some(id))
            {
                return false;
            }
            if next.is_none() && w.visible && !w.minimized && (!drag_active || watched) {
                next = Some(id);
                return false;
            }
            true
        });
        if let Some(id) = next {
            core.request_native_view(ViewAction::OpenWindow(id), now)?;
            self.opening = Some(id);
        }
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

#[cfg(test)]
mod placement_tests {
    use super::Anchor;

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
}
