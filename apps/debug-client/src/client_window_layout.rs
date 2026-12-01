//! Coalesce local geometry changes, keep a single layout write in flight and
//! freeze placement from physical contact through ordered input cleanup.
use super::*;
use anyremote_session::{ErrorCode, MappedWindowLayoutEntry, WindowRole};

#[derive(Default)]
pub(in crate::client) struct WindowLayout {
    generation: u64,
    sampled: Option<(u64, u64)>,
    wire: Option<u64>,
    confirmed: bool,
    anchor: u64,
    sent: Vec<MappedWindowLayoutEntry>,
    retry_after_frame: bool,
    workspace: Option<anyremote_session::ViewerWorkspace>,
}

impl WindowLayout {
    pub(in crate::client) fn current_placement(&self, anchor: u64, revision: u64) -> bool {
        self.sampled == Some((anchor, revision)) && self.confirmed_generation(anchor).is_some()
    }
    pub(in crate::client) fn pending(&self) -> bool {
        self.wire.is_some()
    }

    pub(in crate::client) fn confirmed_generation(&self, anchor: u64) -> Option<u64> {
        (self.confirmed && !self.pending() && self.anchor == anchor).then_some(self.generation)
    }

    pub(in crate::client) fn members(&self, anchor: u64, generation: u64) -> Option<Vec<u64>> {
        (self.confirmed_generation(anchor) == Some(generation))
            .then(|| self.sent.iter().map(|entry| entry.attachment).collect())
    }

    pub(in crate::client) fn reply(&mut self, event: &ServerEvent) -> Result<()> {
        if self.wire.is_none() || event.request_id().map(|id| id.get()) != self.wire {
            return Ok(());
        }
        match event {
            ServerEvent::MappedWindowLayout {
                generation,
                anchor,
                windows,
                ..
            } => {
                ensure!(
                    *anchor == self.anchor
                        && *generation == self.generation
                        && windows.len() == self.sent.len()
                        && windows.iter().all(|w| self.sent.iter().any(|s| (
                            s.attachment,
                            s.mapping_id
                        ) == (
                            w.attachment,
                            w.mapping_id
                        ))),
                    "layout acknowledgement does not match its request"
                );
                self.confirmed = true;
            }
            ServerEvent::Error { error, .. } => {
                self.retry_after_frame =
                    matches!(error.code, ErrorCode::StaleGeometry | ErrorCode::Busy);
            }
            _ => bail!("unexpected reply to mapped window layout"),
        }
        self.wire = None;
        Ok(())
    }

    fn same_layout(&self, anchor: u64, entries: &[MappedWindowLayoutEntry]) -> bool {
        self.anchor == anchor
            && self.sent.len() == entries.len()
            && self.sent.iter().zip(entries).all(|(a, b)| {
                a.attachment == b.attachment && a.origin == b.origin && a.size == b.size
            })
    }
}

impl Client {
    pub(in crate::client) fn sync_mapped_layout(&mut self) -> Result<()> {
        if self.observer.is_none()
            || !self.core.mapped_window_layout
            || !self.core.remote_allowed()
            || self.core.is_desktop()
            || self.views.layout.wire.is_some()
            || self.core.switching.busy()
            || self.core.view_transition()
            || !self.views.close_requests.is_empty()
            || self.views.focus_request.is_some()
            || self.views.native_selection.is_some()
            || !self.input_geometry_ready()
            || !matches!(self.pointer_route, PointerRoute::Direct)
            || self.released_input.is_some()
            || self.core.input.has_pressed_buttons()
            || self.core.input.click_in_progress()
            || self.core.pending_layout_input()
            || self.should_wait_for_keys()
        {
            return Ok(());
        }
        let Some(anchor) = self.core.attachment.as_ref().map(|a| a.id) else {
            return Ok(());
        };
        let revision = viewer::layout::revision();
        let signature = (anchor, revision);
        let state = &self.views.layout;
        if state.sampled == Some(signature)
            && !(state.retry_after_frame
                && state.sent.iter().any(|w| {
                    self.views
                        .landing_view(&self.view, w.attachment)
                        .and_then(|v| v.video.header())
                        .is_some_and(|h| h.mapping_id != w.mapping_id)
                }))
        {
            return Ok(());
        }
        let mut viewers = Vec::new();
        for slot in std::iter::once(&self.view).chain(self.views.parked.values()) {
            // A click on a parked viewer selects a new layout anchor. Its DOWN
            // is still local until flush_selection_press replays it. Arrange
            // that anchor before asking the Host to classify the press.
            let selecting = slot.attachment == Some(anchor) && slot.selection_press.is_some();
            if (!selecting && slot.selection_press.is_some()) || slot.viewer.layout_busy(selecting)
            {
                return Ok(());
            }
            let Some(id) = slot.attachment else { continue };
            let Some(attached) = self.core.retained.get(&id) else {
                continue;
            };
            if attached.target.window_id().is_some_and(|root| {
                self.core
                    .windows
                    .iter()
                    .any(|w| w.window_id == root && w.role == WindowRole::Independent)
            }) {
                viewers.push((id, &slot.viewer));
            }
        }
        let Some(entries) = viewer::layout::measure(anchor, viewers.into_iter()) else {
            return Ok(());
        };
        let workspace = self
            .core
            .workspace_displays
            .then(|| self.view.viewer.workspace())
            .transpose()?;
        let state = &mut self.views.layout;
        state.sampled = Some(signature);
        if state.workspace == workspace
            && state.same_layout(anchor, &entries)
            && !(state.retry_after_frame && state.sent != entries)
        {
            return Ok(());
        }
        let generation = state
            .generation
            .checked_add(1)
            .context("window layout generation exhausted")?;
        let command = Control::SetMappedWindowLayout {
            workspace: workspace.clone(),
            generation,
            anchor,
            windows: entries.clone(),
        };
        state.wire = Some(self.core.control(0, command, Instant::now())?);
        state.confirmed = false;
        state.generation = generation;
        state.anchor = anchor;
        state.sent = entries;
        state.workspace = workspace;
        state.retry_after_frame = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_uses_only_the_anchor_and_members_of_a_confirmed_generation() {
        let entry = |id| MappedWindowLayoutEntry {
            attachment: id,
            mapping_id: id + 4,
            origin: [0, 0],
            size: [160, 100],
        };
        let mut layout = WindowLayout {
            generation: 7,
            wire: Some(5),
            anchor: 10,
            sent: vec![entry(11), entry(10)],
            ..Default::default()
        };
        let reply = |id, windows| ServerEvent::MappedWindowLayout {
            request_id: anyremote_session::RequestId::new(id).unwrap(),
            generation: 7,
            anchor: 10,
            windows,
        };
        assert!(layout.members(10, 7).is_none());
        layout.reply(&reply(4, layout.sent.clone())).unwrap();
        assert!(layout.members(10, 7).is_none());
        assert!(layout.reply(&reply(5, vec![entry(11), entry(12)])).is_err());
        assert!(layout.members(10, 7).is_none());
        layout.reply(&reply(5, layout.sent.clone())).unwrap();
        assert_eq!(layout.members(10, 7), Some(vec![11, 10]));
        assert!(layout.members(11, 7).is_none());
        assert!(layout.members(10, 6).is_none());
        layout.sampled = Some((10, 32));
        assert!(layout.current_placement(10, 32));
        assert!(!layout.current_placement(10, 33));
        layout.wire = Some(8);
        assert!(!layout.current_placement(10, 32));
    }
}
