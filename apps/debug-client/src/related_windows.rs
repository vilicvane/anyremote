//! Follow independent roots which enter the authorized directory while a
//! related view is open. All capture still goes through an ordinary Attach.
use crate::core::{ClientCore, MAX_WINDOW_VIEWS, ViewAction};
use anyremote_session::{Command, RetirementReason, ServerEvent, WindowInfo, WindowRole};
use std::{
    collections::{BTreeMap, BTreeSet},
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
        self.app == w.app_id || self.process.is_some_and(|p| Some(p) == Self::of(w).process)
    }
}

#[derive(Default)]
pub(super) struct RelatedWindows {
    scope: Option<(u64, u64, u64)>,
    // A source is sometimes retired before the same catalog update announces
    // its replacement. The reply to ListWindows delimits that handoff.
    retiring: BTreeMap<u64, Instance>,
    pending: BTreeMap<u64, Instance>,
    // A hidden root can leave the directory and return with the same ID.
    withdrawn: BTreeSet<u64>,
    opening: Option<u64>,
}

impl RelatedWindows {
    pub fn is_opening(&self, id: Option<u64>) -> bool {
        self.opening.is_some() && self.opening == id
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
                ..Self::default()
            };
        }
        scope.is_some()
    }

    fn related(&self, core: &ClientCore, w: &WindowInfo) -> bool {
        core.retained.values().any(|a| {
            !core.closing_view(a.id)
                && core.windows.iter().any(|source| {
                    a.target.window_id() == Some(source.window_id)
                        && Instance::of(source).includes(w)
                })
        }) || self.retiring.values().any(|source| source.includes(w))
    }

    fn observe_new(&mut self, core: &ClientCore, w: &WindowInfo) {
        if w.role == WindowRole::Independent
            && !self.withdrawn.contains(&w.window_id)
            && !core.windows.iter().any(|old| old.window_id == w.window_id)
            && self.pending.len() < MAX_WINDOW_VIEWS
            && self.related(core, w)
        {
            self.pending.insert(w.window_id, Instance::of(w));
        }
    }

    pub fn observe(
        &mut self,
        core: &mut ClientCore,
        event: &ServerEvent,
        now: Instant,
    ) -> anyhow::Result<()> {
        if !self.sync(core) {
            return Ok(());
        }
        match event {
            ServerEvent::WindowOpened { window } => self.observe_new(core, window),
            ServerEvent::AttachmentRetired {
                attachment,
                reason: RetirementReason::SourceClosed,
                ..
            } if !core.closing_view(*attachment) => {
                if let Some(source) = core.retained.get(attachment).and_then(|a| {
                    core.windows
                        .iter()
                        .find(|w| a.target.window_id() == Some(w.window_id))
                }) {
                    let source = Instance::of(source);
                    let wire = core.control(0, Command::ListWindows, now)?;
                    self.retiring.insert(wire, source);
                }
            }
            ServerEvent::Windows {
                request_id,
                windows,
            } if self.retiring.contains_key(&request_id.get()) => {
                for w in windows {
                    self.observe_new(core, w);
                }
                self.retiring.remove(&request_id.get());
            }
            ServerEvent::WindowClosed { window_id } => {
                self.pending.remove(window_id);
                if core
                    .windows
                    .iter()
                    .any(|w| w.window_id == *window_id && self.related(core, w))
                {
                    self.withdrawn.insert(*window_id);
                }
            }
            ServerEvent::Error { request_id, .. } => {
                self.retiring.remove(&request_id.get());
            }
            _ => {}
        }
        Ok(())
    }

    pub fn closing(&mut self, core: &ClientCore, attachment: u64) {
        let Some(target) = core
            .retained
            .get(&attachment)
            .and_then(|a| a.target.window_id())
        else {
            return;
        };
        self.withdrawn.insert(target);
        self.pending.retain(|_, instance| {
            core.retained.values().any(|a| {
                a.id != attachment
                    && !core.closing_view(a.id)
                    && core
                        .windows
                        .iter()
                        .any(|w| a.target.window_id() == Some(w.window_id) && instance.includes(w))
            })
        });
    }

    pub fn advance(&mut self, core: &mut ClientCore, now: Instant) -> anyhow::Result<()> {
        if !self.sync(core) || core.view_transition() || core.releasing_view() {
            return Ok(());
        }
        self.opening = None;
        if core.retained.is_empty() && self.retiring.is_empty() && self.pending.is_empty() {
            self.withdrawn.clear();
        }
        if core.retained.len() >= MAX_WINDOW_VIEWS {
            self.pending.clear();
            return Ok(());
        }
        self.pending.retain(|&id, instance| {
            !core
                .retained
                .values()
                .any(|a| a.target.window_id() == Some(id))
                && core.windows.iter().any(|w| {
                    w.window_id == id && w.role == WindowRole::Independent && instance.includes(w)
                })
        });
        if let Some(w) = core
            .windows
            .iter()
            .find(|w| self.pending.contains_key(&w.window_id) && w.visible && !w.minimized)
        {
            let id = w.window_id;
            self.pending.remove(&id);
            core.request_native_view(ViewAction::OpenWindow(id), now)?;
            self.opening = Some(id);
        }
        Ok(())
    }
}
