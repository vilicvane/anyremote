//! Follow new independent roots of mapped application instances. The directory
//! describes relationships; an ordinary authorized Attach grants each view.
use crate::core::{ClientCore, MAX_WINDOW_VIEWS, ViewAction};
use anyremote_session::{ServerEvent, WindowInfo, WindowRole};
use std::{
    collections::{BTreeSet, VecDeque},
    time::Instant,
};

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
    scope: Option<(u64, u64, u64)>,
    workspace_displays: bool,
    watches: Vec<Watch>,
    pending: VecDeque<u64>,
    opening: Option<u64>,
}

impl RelatedWindows {
    pub fn remember_anchor(&mut self, source: &WindowInfo, anchor: Anchor) {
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
        let watch = self.watches.iter().find(|w| w.instance.includes(window))?;
        if self.workspace_displays {
            return Some([window.geometry.client[0], window.geometry.client[1]]);
        }
        watch.anchor?.project(window.geometry.client)
    }

    pub fn is_opening(&self, id: Option<u64>) -> bool {
        self.opening.is_some() && self.opening == id
    }

    pub fn expects(&self, id: u64) -> bool {
        self.opening == Some(id) || self.pending.contains(&id)
    }

    fn sync(&mut self, core: &ClientCore) -> bool {
        let scope = core
            .connection_id
            .zip(core.windows_session())
            .and_then(|(id, grant)| {
                core.input_desktop
                    .map(|(desktop, _)| (id, grant.generation, desktop))
            })
            .filter(|_| core.remote_allowed() && !core.is_desktop() && !core.switching.busy());
        if self.scope != scope {
            *self = Self {
                scope,
                workspace_displays: core.workspace_displays,
                ..Self::default()
            };
        } else {
            self.workspace_displays = core.workspace_displays;
        }
        scope.is_some()
    }

    /// Called only after the Host has attached this root. Subsequent native
    /// retirements do not end the watch: the application can briefly own no
    /// mapped HWND while recreating one. A deliberate last close ends it.
    pub fn attached(&mut self, core: &ClientCore, w: &WindowInfo) {
        if !self.sync(core) || w.role != WindowRole::Independent {
            return;
        }
        if core.retained.len() == 1 && !self.is_opening(Some(w.window_id)) {
            self.watches.clear();
            self.pending.clear();
        }
        if self.watches.iter().any(|watch| watch.instance.includes(w)) {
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

    fn observe_root(&mut self, w: &WindowInfo) {
        let Some(watch) = self
            .watches
            .iter_mut()
            .find(|watch| watch.instance.includes(w))
        else {
            return;
        };
        if watch.seen.insert(w.window_id)
            && w.role == WindowRole::Independent
            && self.pending.len() < MAX_WINDOW_VIEWS
        {
            self.pending.push_back(w.window_id);
        }
    }

    pub fn observe(&mut self, core: &ClientCore, event: &ServerEvent) {
        if !self.sync(core) || self.watches.is_empty() {
            return;
        }
        match event {
            ServerEvent::WindowOpened { window } => self.observe_root(window),
            ServerEvent::Windows { windows, .. } => {
                for w in windows {
                    self.observe_root(w);
                }
            }
            ServerEvent::WindowClosed { window_id } => self.pending.retain(|id| id != window_id),
            _ => {}
        }
    }

    pub fn closing(&mut self, core: &ClientCore, attachment: u64) {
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

    pub fn advance(&mut self, core: &mut ClientCore, now: Instant) -> anyhow::Result<()> {
        if !self.sync(core) || core.view_transition() || core.releasing_view() {
            return Ok(());
        }
        self.opening = None;
        if core.retained.len() >= MAX_WINDOW_VIEWS {
            self.pending.clear();
        }
        let mut next = None;
        self.pending.retain(|&id| {
            let Some(w) = core.windows.iter().find(|w| w.window_id == id) else {
                return false;
            };
            if w.role != WindowRole::Independent
                || !self.watches.iter().any(|watch| watch.instance.includes(w))
                || core
                    .retained
                    .values()
                    .any(|a| a.target.window_id() == Some(id))
            {
                return false;
            }
            if next.is_none() && w.visible && !w.minimized {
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
