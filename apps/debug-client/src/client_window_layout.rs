//! Coalesce local geometry changes, keep a single layout write in flight and
//! freeze placement from physical contact through ordered input cleanup.
use super::*;
use anyremote_session::{ErrorCode, MappedWindowLayoutEntry, WindowRole};

fn screen_rect(base: [i32; 2], entry: &MappedWindowLayoutEntry) -> [i64; 4] {
    let left = i64::from(base[0]) + i64::from(entry.origin[0]);
    let top = i64::from(base[1]) + i64::from(entry.origin[1]);
    [
        left,
        top,
        left + i64::from(entry.size[0]),
        top + i64::from(entry.size[1]),
    ]
}

fn rects_overlap(a: [i64; 4], b: [i64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

#[derive(Default)]
pub(in crate::client) struct WindowLayout {
    generation: u64,
    sampled_revision: Option<u64>,
    deferred_overlap_reorder: bool,
    wire: Option<u64>,
    confirmed: bool,
    anchor: u64,
    anchor_origin: [i32; 2],
    sent: Vec<MappedWindowLayoutEntry>,
    retry_after_frame: bool,
    retry_busy: bool,
    workspace: Option<anyremote_session::ViewerWorkspace>,
}

impl WindowLayout {
    pub(in crate::client) fn current_placement(&self, attachment: u64, revision: u64) -> bool {
        self.sampled_revision == Some(revision)
            && !self.deferred_overlap_reorder
            && self.confirmed_generation(attachment).is_some()
    }

    pub(in crate::client) fn pending(&self) -> bool {
        self.wire.is_some()
    }

    pub(in crate::client) fn confirmed_generation(&self, attachment: u64) -> Option<u64> {
        (self.confirmed
            && !self.pending()
            && self.sent.iter().any(|entry| entry.attachment == attachment))
        .then_some(self.generation)
    }

    pub(in crate::client) fn members(&self, attachment: u64, generation: u64) -> Option<Vec<u64>> {
        (self.confirmed_generation(attachment) == Some(generation))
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
                self.retry_busy = error.code == ErrorCode::Busy;
                self.retry_after_frame = error.code == ErrorCode::StaleGeometry;
            }
            _ => bail!("unexpected reply to mapped window layout"),
        }
        self.wire = None;
        Ok(())
    }

    fn same_member_geometries(
        &self,
        anchor_origin: [i32; 2],
        entries: &[MappedWindowLayoutEntry],
    ) -> bool {
        self.confirmed
            && self.sent.len() == entries.len()
            && entries.iter().all(|entry| {
                let target_rect = screen_rect(anchor_origin, entry);
                self.sent.iter().any(|sent| {
                    sent.attachment == entry.attachment
                        && sent.mapping_id == entry.mapping_id
                        && sent.size == entry.size
                        && screen_rect(self.anchor_origin, sent) == target_rect
                })
            })
    }

    fn same_stage_placement(
        &self,
        anchor_origin: [i32; 2],
        entries: &[MappedWindowLayoutEntry],
    ) -> bool {
        if !self.same_member_geometries(anchor_origin, entries) {
            return false;
        }
        for i in 0..entries.len() {
            let rect_i = screen_rect(anchor_origin, &entries[i]);
            let Some(sent_i) = self
                .sent
                .iter()
                .position(|s| s.attachment == entries[i].attachment)
            else {
                return false;
            };
            for entry_j in &entries[(i + 1)..] {
                let rect_j = screen_rect(anchor_origin, entry_j);
                if !rects_overlap(rect_i, rect_j) {
                    continue;
                }
                let Some(sent_j) = self
                    .sent
                    .iter()
                    .position(|s| s.attachment == entry_j.attachment)
                else {
                    return false;
                };
                if sent_i >= sent_j {
                    return false;
                }
            }
        }
        true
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
            || self.views.deferred_api_view.is_some()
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
        let selecting_active =
            self.view.attachment == Some(anchor) && self.view.selection_press.is_some();
        let revision = viewer::layout::revision();
        let state = &self.views.layout;
        if state.sampled_revision == Some(revision)
            && (!state.deferred_overlap_reorder || selecting_active)
            && !state.retry_busy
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
                self.core.windows.iter().any(|w| {
                    w.window_id == root && w.role == WindowRole::Independent && !w.transient_popup
                })
            }) {
                viewers.push((id, &slot.viewer));
            }
        }
        let Some((anchor_origin, entries)) =
            viewer::layout::measure_with_origin(anchor, viewers.into_iter())
        else {
            return Ok(());
        };
        let workspace = if self.core.workspace_displays {
            match self.view.viewer.workspace() {
                Ok(workspace) => {
                    self.core.client_workspace_monitors = workspace.monitors.clone();
                    Some(workspace)
                }
                // Display hotplug, session lock, or RDP reconnect can transiently
                // expose zero monitors or a mid-transition topology. Wait for the
                // next display/layout wake instead of terminating the connection.
                Err(_) => return Ok(()),
            }
        } else {
            None
        };
        let state = &mut self.views.layout;
        state.sampled_revision = Some(revision);
        let same_monitors = state.workspace.as_ref().map(|w| &w.monitors)
            == workspace.as_ref().map(|w| &w.monitors);
        if same_monitors && !state.retry_busy {
            if state.same_stage_placement(anchor_origin, &entries) {
                state.deferred_overlap_reorder = false;
                return Ok(());
            }
            if selecting_active && state.same_member_geometries(anchor_origin, &entries) {
                // Every mapped window is already at its confirmed physical screen
                // position; replay the pending selection press immediately and
                // reconcile background z-order once the interaction finishes.
                state.deferred_overlap_reorder = true;
                return Ok(());
            }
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
        state.deferred_overlap_reorder = false;
        state.generation = generation;
        state.anchor = anchor;
        state.anchor_origin = anchor_origin;
        state.sent = entries;
        state.workspace = workspace;
        state.retry_after_frame = false;
        state.retry_busy = false;
        Ok(())
    }

    pub(in crate::client) fn sync_window_occlusion(&mut self) -> Result<()> {
        if self.observer.is_none()
            || !self.core.window_occlusion_supported
            || !self.core.remote_allowed()
            || self.views.occlusion.wire.is_some()
        {
            return Ok(());
        }
        let mut viewers = Vec::new();
        let mut members = Vec::new();
        if self.core.is_desktop() {
            // Only observe Desktop occlusion once the viewer has actually
            // entered fullscreen on its destination virtual desktop so the
            // transient pre-fullscreen Windowed/MoveWindowToDesktop phase can
            // never prematurely pause Desktop entry.
            if let Some(id) = self.view.attachment
                && self
                    .core
                    .retained
                    .get(&id)
                    .is_some_and(|a| a.target.window_id().is_none())
                && self.view.viewer.is_desktop_fullscreen()
            {
                viewers.push((id, &self.view.viewer));
                members.push(id);
            }
        } else {
            for slot in std::iter::once(&self.view).chain(self.views.parked.values()) {
                let Some(id) = slot.attachment else { continue };
                let Some(attached) = self.core.retained.get(&id) else {
                    continue;
                };
                if attached.target.window_id().is_some_and(|root| {
                    self.core.windows.iter().any(|w| {
                        w.window_id == root
                            && w.role == WindowRole::Independent
                            && !w.transient_popup
                            && !w.floating_overlay
                    })
                }) {
                    viewers.push((id, &slot.viewer));
                    members.push(id);
                }
            }
        }
        members.sort_unstable();

        let now = Instant::now();
        let layout_rev = viewer::layout::revision();
        let own_cloak_rev = viewer::occlusion::own_cloak_revision();
        let foreign_rev = viewer::occlusion::revision();
        let state = &mut self.views.occlusion;
        let own_changed = state.last_layout_rev != Some(layout_rev)
            || state.last_own_cloak_rev != Some(own_cloak_rev)
            || state.last_members != members;
        let foreign_changed = state.last_foreign_rev != Some(foreign_rev);
        let deferred_due = state.deferred_until.is_some_and(|due| now >= due);
        if !own_changed && !foreign_changed && !deferred_due {
            return Ok(());
        }
        const FOREIGN_COALESCE: std::time::Duration = std::time::Duration::from_millis(150);
        if !own_changed
            && let Some(last) = state.last_sample
            && now.saturating_duration_since(last) < FOREIGN_COALESCE
        {
            state.deferred_until = Some(last + FOREIGN_COALESCE);
            return Ok(());
        }

        state.deferred_until = None;
        state.last_sample = Some(now);
        state.last_layout_rev = Some(layout_rev);
        state.last_own_cloak_rev = Some(own_cloak_rev);
        state.last_foreign_rev = Some(foreign_rev);
        state.last_members = members;

        let occluded = viewer::occlusion::measure_occluded_attachments(viewers.into_iter());
        if occluded == state.sent {
            return Ok(());
        }
        let command = Control::SetWindowOcclusion {
            attachments: occluded.clone(),
        };
        let req = self.core.control(0, command, now)?;
        let state = &mut self.views.occlusion;
        state.wire = Some(req);
        state.sent = occluded;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_generation_spans_stage_members_without_redundant_anchor_invalidation() {
        let entry = |id, x| MappedWindowLayoutEntry {
            attachment: id,
            mapping_id: id + 4,
            origin: [x, 0],
            size: [160, 100],
        };
        let mut layout = WindowLayout {
            generation: 7,
            wire: Some(5),
            anchor: 10,
            anchor_origin: [200, 100],
            sent: vec![entry(11, 300), entry(10, 0)],
            ..Default::default()
        };
        let reply = |id, windows| ServerEvent::MappedWindowLayout {
            request_id: anyremote_session::RequestId::new(id).unwrap(),
            generation: 7,
            anchor: 10,
            windows,
            workspace_origin: [0, 0],
        };
        assert!(layout.members(10, 7).is_none());
        layout.reply(&reply(4, layout.sent.clone())).unwrap();
        assert!(layout.members(10, 7).is_none());
        assert!(
            layout
                .reply(&reply(5, vec![entry(11, 300), entry(12, 0)]))
                .is_err()
        );
        assert!(layout.members(10, 7).is_none());
        layout.reply(&reply(5, layout.sent.clone())).unwrap();
        assert_eq!(layout.members(10, 7), Some(vec![11, 10]));
        assert_eq!(layout.members(11, 7), Some(vec![11, 10]));
        assert!(layout.members(12, 7).is_none());
        assert!(layout.members(10, 6).is_none());

        // Switching anchor from 10 ([200,100]) to 11 ([500,100]) with non-overlapping
        // side-by-side windows preserves the exact same stage placement.
        let from_11 = vec![entry(11, 0), entry(10, -300)];
        assert!(layout.same_stage_placement([500, 100], &from_11));
        let reordered_non_overlapping = vec![entry(10, -300), entry(11, 0)];
        assert!(layout.same_stage_placement([500, 100], &reordered_non_overlapping));

        // Overlapping windows detect z-order reversal while keeping geometry match.
        let mut overlapping = WindowLayout {
            confirmed: true,
            generation: 8,
            anchor: 10,
            anchor_origin: [200, 100],
            sent: vec![entry(10, 0), entry(11, 80)],
            ..Default::default()
        };
        let flipped_overlap = vec![entry(11, 0), entry(10, -80)];
        assert!(overlapping.same_member_geometries([280, 100], &flipped_overlap));
        assert!(!overlapping.same_stage_placement([280, 100], &flipped_overlap));

        overlapping.sampled_revision = Some(32);
        assert!(overlapping.current_placement(10, 32));
        assert!(overlapping.current_placement(11, 32));
        assert!(!overlapping.current_placement(10, 33));
        overlapping.wire = Some(9);
        assert!(!overlapping.current_placement(10, 32));
    }

    #[test]
    fn busy_error_marks_immediate_retry_without_waiting_for_new_video_mapping() {
        let mut layout = WindowLayout {
            generation: 3,
            wire: Some(12),
            anchor: 1,
            ..Default::default()
        };
        layout
            .reply(&ServerEvent::Error {
                request_id: anyremote_session::RequestId::new(12).unwrap(),
                attachment: Some(1),
                error: anyremote_session::Failure {
                    code: ErrorCode::Busy,
                    message: "busy".into(),
                },
            })
            .unwrap();
        assert!(!layout.pending());
        assert!(layout.retry_busy);
        assert!(!layout.retry_after_frame);
    }
}
