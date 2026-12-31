//! Parent-owned presentation mappings. No WGC, GPU or encoder resource lives here.
use crate::{
    family::Member,
    media_ipc::{SceneSource, SceneSpec, SurfaceSpec, VideoTier},
    media_process::MediaProcess,
    native,
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{
    Attachment, Geometry, ServerEvent,
    media::{VideoFrame, ViewMapping},
};
use anyremote_windows_control::{ClientPoint, TrackedWindow, WindowSnapshot};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        DwmGetWindowAttribute, DwmSetWindowAttribute,
    },
    UI::WindowsAndMessaging::{IsChild, IsWindow, WindowFromPoint},
};

/// Temporarily disables Windows 11 rounded corners on a captured remote window
/// so WGC fills all four corners with real pixels (eliminating black corner
/// triangles when the local viewer is snapped/square via FancyZones and H.264
/// 4:2:0 dark corner bleed when rounded by local DWM). Restores on Drop.
struct CornerSquareGuard {
    hwnd: HWND,
    previous: DWM_WINDOW_CORNER_PREFERENCE,
    applied: bool,
}

impl CornerSquareGuard {
    fn acquire(hwnd: HWND) -> Self {
        let mut previous = DWM_WINDOW_CORNER_PREFERENCE(0);
        // SAFETY: read/write scalar DWM corner preference on a live HWND.
        let applied = unsafe {
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&mut previous as *mut DWM_WINDOW_CORNER_PREFERENCE).cast(),
                size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
            if previous == DWMWCP_DONOTROUND {
                false
            } else {
                let square = DWMWCP_DONOTROUND;
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&square as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                    size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                )
                .is_ok()
            }
        };
        Self {
            hwnd,
            previous,
            applied,
        }
    }
}

impl Drop for CornerSquareGuard {
    fn drop(&mut self) {
        if !self.applied {
            return;
        }
        // SAFETY: restore original scalar corner preference if HWND is still live.
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&self.previous as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                    size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }
        }
    }
}

const MAP_HISTORY: usize = 64;

struct PresentedSurface {
    snapshot: WindowSnapshot,
    /// Wire `Geometry.client` content rectangle presented for this surface.
    content: anyremote_windows_control::Rect,
}

struct Mapping {
    id: u64,
    surfaces: Vec<PresentedSurface>,
    origin: [i32; 2],
}

pub(crate) struct HeldFrame<'a> {
    pub id: u64,
    pub accepted_origin: Option<&'a WindowSnapshot>,
    pub captured_translation: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MappingState {
    Current,
    ChangedFrame,
    ChangedTarget,
}

impl MappingState {
    fn member(old: &WindowSnapshot, live: &WindowSnapshot) -> Self {
        if old.id != live.id
            || old.owner != live.owner
            || old.foreground != live.foreground
            || old.visible != live.visible
            || old.enabled != live.enabled
            || old.minimized != live.minimized
            || old.maximized != live.maximized
        {
            Self::ChangedTarget
        } else if same_input(old, live) {
            Self::Current
        } else {
            Self::ChangedFrame
        }
    }
}

/// A held MOVE already has a receiver. A foreground change caused by its
/// accepted DOWN can advance the input revision without moving a single pixel.
pub(crate) fn same_landing(old: &WindowSnapshot, live: &WindowSnapshot) -> bool {
    old.layout_matches(live)
        && old.window == live.window
        && old.client == live.client
        && old.position_revision == live.position_revision
        && old.owner == live.owner
        && old.visible
        && live.visible
        && old.enabled
        && live.enabled
        && !old.minimized
        && !live.minimized
        && old.maximized == live.maximized
}

pub(crate) struct WindowStream {
    identity: Attachment,
    root: TrackedWindow,
    members: Vec<Member>,
    scene: SceneSpec,
    next_mapping: u64,
    mappings: VecDeque<Mapping>,
    media: Rc<RefCell<MediaProcess>>,
    diagnostics: bool,
    _corner_guard: Option<CornerSquareGuard>,
}

impl Drop for WindowStream {
    fn drop(&mut self) {
        self.trace("stream_drop_begin");
        // Only logical retirement runs on the input actor. The supervised child
        // acknowledges native resource cleanup independently, with a deadline.
        if let Err(error) = self.media.borrow_mut().set_scene(None) {
            crate::diagnostic!("media retirement: {error:#}");
        }
        self.trace("stream_drop_end");
    }
}

impl WindowStream {
    #[cfg(test)]
    pub fn new(
        identity: Attachment,
        root: &TrackedWindow,
        members: &[Member],
        media: Rc<RefCell<MediaProcess>>,
        diagnostics: bool,
    ) -> Result<Self> {
        Self::new_with_options(
            identity,
            root,
            members,
            media,
            diagnostics,
            false,
            VideoTier::Active,
        )
    }

    pub fn new_with_options(
        identity: Attachment,
        root: &TrackedWindow,
        members: &[Member],
        media: Rc<RefCell<MediaProcess>>,
        diagnostics: bool,
        allow_translation: bool,
        video_tier: VideoTier,
    ) -> Result<Self> {
        let preserve_alpha = members
            .iter()
            .any(|m| m.transient_popup || m.floating_overlay);
        let scene = SceneSpec {
            identity: identity.clone(),
            revision: 1,
            capture_epoch: 0,
            source: SceneSource::WindowFamily {
                drag_visual: None,
                allow_translation,
                preserve_alpha,
                video_tier,
                surfaces: members
                    .iter()
                    .map(|m| SurfaceSpec::from_snapshot(&m.snapshot))
                    .collect(),
            },
        };
        let corner_guard = (!preserve_alpha).then(|| CornerSquareGuard::acquire(root.hwnd()));
        media.borrow_mut().set_scene(Some(scene.clone()))?;
        Ok(Self {
            identity,
            root: root.clone(),
            members: members.to_vec(),
            scene,
            next_mapping: 1,
            mappings: VecDeque::new(),
            media,
            diagnostics,
            _corner_guard: corner_guard,
        })
    }

    pub fn set_allow_translation(&mut self, allow: bool) -> Result<()> {
        let SceneSource::WindowFamily {
            allow_translation, ..
        } = &mut self.scene.source
        else {
            anyhow::bail!("window stream requires a window family");
        };
        if *allow_translation != allow {
            *allow_translation = allow;
            self.refresh()?;
        }
        Ok(())
    }

    pub fn set_video_tier(&mut self, tier: VideoTier) -> Result<()> {
        if let Some(needs_refresh) = apply_window_mode_update(&mut self.scene, None, tier)? {
            if needs_refresh {
                self.refresh()?;
            } else {
                self.media
                    .borrow_mut()
                    .set_scene(Some(self.scene.clone()))?;
            }
        }
        Ok(())
    }

    pub fn set_active_mode(&mut self, allow: bool, tier: VideoTier) -> Result<()> {
        if let Some(needs_refresh) = apply_window_mode_update(&mut self.scene, Some(allow), tier)? {
            if needs_refresh {
                self.refresh()?;
            } else {
                self.media
                    .borrow_mut()
                    .set_scene(Some(self.scene.clone()))?;
            }
        }
        Ok(())
    }

    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }

    pub fn observe(&mut self, members: &[Member]) -> Result<()> {
        let surfaces = members
            .iter()
            .map(|m| SurfaceSpec::from_snapshot(&m.snapshot))
            .collect::<Vec<_>>();
        self.members = members.to_vec();
        let SceneSource::WindowFamily {
            surfaces: previous,
            allow_translation,
            ..
        } = &mut self.scene.source
        else {
            anyhow::bail!("window stream requires a window family");
        };
        let root_id = self.root.id().value();
        let prev_root = previous.iter().find(|s| s.window_id == root_id);
        let next_root = surfaces.iter().find(|s| s.window_id == root_id);
        let (scene_changed, root_changed, input_only_changed) = if *allow_translation {
            let changed = previous.len() != surfaces.len()
                || previous
                    .iter()
                    .zip(&surfaces)
                    .any(|(a, b)| !a.same_layout_as(b));
            let root_layout_changed = match (prev_root, next_root) {
                (Some(a), Some(b)) => !a.same_layout_as(b),
                _ => true,
            };
            (changed, root_layout_changed, false)
        } else {
            let visual_changed = previous.len() != surfaces.len()
                || previous
                    .iter()
                    .zip(&surfaces)
                    .any(|(a, b)| !same_visual_surface_spec(a, b));
            let root_visual_changed = match (prev_root, next_root) {
                (Some(a), Some(b)) => !same_visual_surface_spec(a, b),
                _ => true,
            };
            let input_changed = !visual_changed && *previous != surfaces;
            (visual_changed, root_visual_changed, input_changed)
        };
        let membership_changed = previous.len() != surfaces.len()
            || previous.iter().zip(&surfaces).any(|(a, b)| {
                a.window_id != b.window_id
                    || a.hwnd != b.hwnd
                    || a.pid != b.pid
                    || a.thread_id != b.thread_id
            });
        if scene_changed {
            *previous = surfaces;
            if root_changed {
                self.refresh()?;
            } else if membership_changed {
                // Owned popups were added, removed, or reordered while the root
                // remained unchanged. Update the authorized member list in the
                // worker WITHOUT bumping `scene.revision` so in-flight P-frames
                // publish cleanly without forced IDRs. Pure owned-popup motion
                // or resizing is tracked live by `media_worker` at 66 Hz with
                // zero IPC `Command::Configure` traffic.
                self.media
                    .borrow_mut()
                    .set_scene(Some(self.scene.clone()))?;
            }
        } else if input_only_changed {
            // Pure non-geometric `input_revision` advance (e.g., Chrome tab
            // title or accessible-state WinEvent): keep the active scene
            // revision intact so in-flight encodes are never discarded into
            // spurious IDRs, while scheduling a lightweight delta refresh so
            // even a static window publishes the updated `input_revision`.
            *previous = surfaces;
            self.refresh_frame();
        }
        Ok(())
    }

    pub fn drag_visual(&self) -> Option<crate::media_ipc::DragVisualSpec> {
        match &self.scene.source {
            SceneSource::WindowFamily { drag_visual, .. } => *drag_visual,
            SceneSource::Monitor { .. } => None,
        }
    }

    pub fn feedback_source(&self, revision: u64) -> Option<crate::media_ipc::DragVisualSpec> {
        (revision == self.scene.revision)
            .then(|| self.drag_visual())
            .flatten()
    }

    pub fn set_drag_visual(
        &mut self,
        visual: Option<crate::media_ipc::DragVisualSpec>,
    ) -> Result<()> {
        let SceneSource::WindowFamily { drag_visual, .. } = &mut self.scene.source else {
            anyhow::bail!("window stream requires a window family");
        };
        if *drag_visual != visual {
            *drag_visual = visual;
            self.refresh()?;
        }
        Ok(())
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.scene.revision = self
            .scene
            .revision
            .checked_add(1)
            .context("media scene identity exhausted")?;
        self.media.borrow_mut().set_scene(Some(self.scene.clone()))
    }

    pub fn invalidated(&mut self, revision: u64) -> Result<()> {
        if revision == self.scene.revision {
            self.refresh()?;
        }
        Ok(())
    }

    pub fn request_keyframe(&mut self) {
        if let Err(error) = self.media.borrow_mut().request_keyframe(self.identity.id) {
            crate::diagnostic!("media keyframe: {error:#}");
        }
    }

    pub fn refresh_frame(&mut self) {
        if let Err(error) = self.media.borrow_mut().refresh_frame(self.identity.id) {
            crate::diagnostic!("media frame refresh: {error:#}");
        }
    }

    pub fn last_mapping_id(&self) -> u64 {
        self.next_mapping - 1
    }

    /// A mode or viewport barrier retires keyboard admission along with the old
    /// pointer mappings. The client also waits until it presents the new frame.
    pub fn capture_ready(&self) -> bool {
        self.scene.capture_epoch == 0 || !self.mappings.is_empty()
    }

    /// Called after the source has settled on its actual DPI and client size.
    /// Earlier geometry, encodes and cached capture pixels all retire together.
    /// Only frames from fresh capture sessions can receive the returned ID or higher.
    pub fn viewport_barrier(&mut self) -> Result<u64> {
        self.mappings.clear();
        self.scene.capture_epoch = self
            .scene
            .capture_epoch
            .checked_add(1)
            .context("viewport capture identity exhausted")?;
        self.refresh()?;
        Ok(self.next_mapping)
    }

    /// Retires old pointer mappings and requests a fresh delta frame without
    /// reopening WGC or forcing an IDR when geometry, monitor, and DPI did not change.
    pub fn frame_barrier(&mut self) -> Result<u64> {
        self.mappings.clear();
        self.refresh()?;
        self.refresh_frame();
        Ok(self.next_mapping)
    }

    pub fn sent(&mut self, delivered: bool) {
        if let Err(error) = self.media.borrow_mut().sent(self.identity.id, delivered) {
            crate::diagnostic!("media credit: {error:#}");
        }
    }

    fn visible(&self) -> Vec<&Member> {
        let root_visible = self.members.iter().any(|m| {
            m.target.id().value() == self.root.id().value()
                && m.snapshot.visible
                && !m.snapshot.minimized
        });
        self.members
            .iter()
            .filter(|m| root_visible && m.snapshot.visible && !m.snapshot.minimized)
            .collect()
    }

    fn mapping_state(&self, surfaces: &[PresentedSurface]) -> Result<MappingState> {
        let members = self.visible();
        if surfaces.len() != members.len() {
            return Ok(MappingState::ChangedTarget);
        }
        let mut state = MappingState::Current;
        for (surface, member) in surfaces.iter().zip(members) {
            if surface.snapshot.id != member.target.id() {
                return Ok(MappingState::ChangedTarget);
            }
            match MappingState::member(&surface.snapshot, &member.target.snapshot()?) {
                MappingState::Current => {}
                MappingState::ChangedFrame => state = MappingState::ChangedFrame,
                MappingState::ChangedTarget => return Ok(MappingState::ChangedTarget),
            }
        }
        Ok(state)
    }

    pub fn complete(
        &mut self,
        revision: u64,
        mut frame: VideoFrame,
    ) -> Result<Option<(ServerEvent, VideoFrame)>> {
        if frame.header.attachment != self.identity.id {
            return Ok(None);
        }
        let result = self.bind_frame(revision, &mut frame);
        match result {
            Ok(Some(mapping)) => Ok(Some((mapping, frame))),
            other => {
                // Every rejected picture returns its single credit, including
                // transient native observation errors and stale scene revisions.
                self.sent(false);
                other.map(|_| None)
            }
        }
    }

    fn bind_frame(&mut self, revision: u64, frame: &mut VideoFrame) -> Result<Option<ServerEvent>> {
        if revision != self.scene.revision {
            return Ok(None);
        }
        let root = self.root.snapshot()?;
        let ViewMapping::Window {
            window_id,
            geometry: wire_geometry,
            surfaces: wire_surfaces,
        } = &mut frame.header.mapping
        else {
            return Ok(None);
        };
        let SceneSource::WindowFamily {
            surfaces: specs,
            allow_translation,
            ..
        } = &self.scene.source
        else {
            unreachable!()
        };
        let allow_translation = *allow_translation;
        let rect_size = |r: [i32; 4]| (r[2].saturating_sub(r[0]), r[3].saturating_sub(r[1]));
        let members = self.visible();
        let root_id = self.root.id().value();
        let root_member = members.iter().find(|m| m.target.id() == self.root.id());
        let root_live_spec = SurfaceSpec::from_snapshot(&root);
        let root_ok = root_member.is_some()
            && crate::media_stream::has_valid_surface_geometry(&root)
            && *window_id == root_id
            && wire_surfaces.iter().any(|w| w.window_id == root_id)
            && if allow_translation {
                specs
                    .iter()
                    .any(|s| s.window_id == root_id && s.matches_native_layout(&root))
                    && rect_size(wire_geometry.window) == rect_size(root_live_spec.geometry.window)
                    && rect_size(wire_geometry.client) == rect_size(root_live_spec.geometry.client)
                    && root_member.is_some_and(|m| {
                        m.snapshot.id == root.id
                            && m.snapshot.owner == root.owner
                            && m.snapshot.visible == root.visible
                            && m.snapshot.enabled == root.enabled
                            && m.snapshot.minimized == root.minimized
                            && m.snapshot.maximized == root.maximized
                            && m.snapshot.layout_matches(&root)
                    })
            } else {
                specs
                    .iter()
                    .any(|s| s.window_id == root_id && s.matches_native(&root))
                    && wire_geometry.window == root_live_spec.geometry.window
                    && wire_geometry.client == root_live_spec.geometry.client
                    && root_member.is_some_and(|m| same_visual_surface(&m.snapshot, &root))
            };
        if !root_ok {
            return Ok(None);
        }
        let mut live_snapshots = Vec::with_capacity(wire_surfaces.len());
        let mut valid = true;
        for wire in wire_surfaces.iter() {
            if wire.window_id == root_id {
                if !allow_translation
                    && (wire.geometry.window != root_live_spec.geometry.window
                        || wire.geometry.client != root_live_spec.geometry.client
                        || wire.enabled != root.enabled
                        || wire.foreground != root.foreground)
                {
                    valid = false;
                    break;
                }
                live_snapshots.push(root.clone());
                continue;
            }
            if let Some(member) = members
                .iter()
                .find(|m| m.target.id().value() == wire.window_id)
            {
                let live_result = {
                    let mut last = member.target.snapshot();
                    for _ in 0..3 {
                        if !matches!(last, Err(anyremote_windows_control::Error::StateChanged)) {
                            break;
                        }
                        last = member.target.snapshot();
                    }
                    last
                };
                match live_result {
                    Ok(live) => {
                        let live_spec = SurfaceSpec::from_snapshot(&live);
                        let wire_matches_live = wire.geometry.window == live_spec.geometry.window
                            && wire.geometry.client == live_spec.geometry.client
                            && wire.enabled == live.enabled
                            && wire.foreground == live.foreground;
                        let exact_match = if allow_translation {
                            member.snapshot.layout_matches(&live)
                                && rect_size(wire.geometry.window)
                                    == rect_size(live_spec.geometry.window)
                                && rect_size(wire.geometry.client)
                                    == rect_size(live_spec.geometry.client)
                        } else {
                            same_visual_surface(&member.snapshot, &live) && wire_matches_live
                        };
                        if (exact_match || (member.no_activate && wire_matches_live))
                            && crate::media_stream::has_valid_surface_geometry(&live)
                        {
                            live_snapshots.push(live);
                        } else if !member.no_activate {
                            // Activating owned dialogs/menus still require exact
                            // geometry lockstep. Non-activating popups (e.g.
                            // sliding browser tab hover cards) publish their
                            // honest captured pixels without discarding the
                            // P-frame into a forced IDR.
                            valid = false;
                            break;
                        }
                    }
                    Err(
                        anyremote_windows_control::Error::Closed
                        | anyremote_windows_control::Error::StaleTarget,
                    ) => {
                        if !member.no_activate {
                            valid = false;
                            break;
                        }
                    }
                    Err(anyremote_windows_control::Error::StateChanged) if member.no_activate => {
                        // Mid-SetWindowPos race on a sliding non-activating
                        // hover card: keep the honest captured frame without
                        // failing bind or forcing an IDR.
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            // A non-activating hover card or tooltip that closed during the
            // 3 ms encode may already be absent from `members`; keep its wire
            // surface honest for the rendered pixels while omitting it from
            // `live_snapshots` (root input validation still re-checks live).
        }
        if !valid {
            return Ok(None);
        }
        let snapshots = live_snapshots;
        let origin = if allow_translation {
            [
                wire_geometry.capture_origin[0]
                    .saturating_add(root.window.left.saturating_sub(wire_geometry.window[0])),
                wire_geometry.capture_origin[1]
                    .saturating_add(root.window.top.saturating_sub(wire_geometry.window[1])),
            ]
        } else {
            wire_geometry.capture_origin
        };
        let mapping_id = self.next_mapping;
        self.next_mapping = self
            .next_mapping
            .checked_add(1)
            .context("mapping identity exhausted")?;
        frame.header.mapping_id = mapping_id;
        let root_content = crate::window_frame::root_content_rect(&root);
        *wire_geometry = geometry_with_content(&root, root_content, origin);
        let mut presented_surfaces = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            let content = if snapshot.id == self.root.id() {
                root_content
            } else {
                crate::window_frame::owned_content_rect(&snapshot)
            };
            if let Some(surface) = wire_surfaces
                .iter_mut()
                .find(|s| s.window_id == snapshot.id.value())
            {
                surface.geometry = geometry_with_content(&snapshot, content, origin);
            }
            presented_surfaces.push(PresentedSurface { snapshot, content });
        }
        for surface in wire_surfaces.iter_mut() {
            if !presented_surfaces
                .iter()
                .any(|s| s.snapshot.id.value() == surface.window_id)
            {
                surface.geometry.capture_origin = origin;
            }
        }
        frame.validate()?;
        self.mappings.push_back(Mapping {
            id: mapping_id,
            surfaces: presented_surfaces,
            origin,
        });
        while self.mappings.len() > MAP_HISTORY {
            self.mappings.pop_front();
        }
        let mapping = ServerEvent::Mapping {
            root_drag: None,
            root_resize: None,
            attachment: self.identity.id,
            mapping_id,
            mapping: frame.header.mapping.clone(),
            size: frame.header.size,
        };
        Ok(Some(mapping))
    }

    /// The client supplied a presented root, not its focus or a sibling surface.
    pub fn layout_root(&self, mapping_id: u64) -> Result<(TrackedWindow, WindowSnapshot)> {
        let before = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .and_then(|m| m.surfaces.iter().find(|s| s.snapshot.id == self.root.id()))
            .map(|s| &s.snapshot)
            .context("layout root is absent from the retained mapping")?;
        let live = self.root.snapshot()?;
        ensure!(
            live.owner == before.owner && live.visible && live.enabled && !live.minimized,
            "layout needs a visible independent window"
        );
        ensure!(
            before.window == live.window
                && before.client == live.client
                && before.dpi == live.dpi
                && before.maximized == live.maximized
                && before.layout_revision == live.layout_revision
                && before.position_revision == live.position_revision,
            anyremote_windows_control::Error::StaleGeometry
        );
        Ok((self.root.clone(), live))
    }

    pub fn pointer(
        &self,
        mapping_id: u64,
        point: [i32; 2],
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        self.mapped_point(mapping_id, point, false)
    }

    /// Resolves a wheel target pixel against the presented mapping, tolerating
    /// non-geometric `input_revision` updates (such as title/tooltip/scrollbar
    /// WinEvents during scrolling) while strictly verifying live geometry,
    /// visibility, layout, and interactive surface occlusion.
    pub fn wheel_pointer(
        &self,
        mapping_id: u64,
        point: [i32; 2],
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        self.mapped_point(mapping_id, point, true)
    }

    fn owned_receives_pointer(
        &self,
        id: anyremote_windows_control::WindowId,
        screen: [i32; 2],
    ) -> bool {
        if id == self.root.id() {
            return false;
        }
        let Some(member) = self.members.iter().find(|member| member.target.id() == id) else {
            return false;
        };
        owned_surface_receives_pointer(member.no_activate, member.click_through, || {
            window_point_hits_hwnd(member.target.hwnd(), screen)
        })
    }

    /// A read-only hit can be queried again on a newly presented frame.
    /// Click-through non-activating owned popups (such as tab hover cards or
    /// tooltips) appearing or disappearing do not invalidate a root hit test,
    /// whereas interactive popups (such as WinUI `Xaml_WindowedPopupClass`
    /// dropdowns) receive pointer input and cover the root.
    pub fn hit_point(
        &self,
        mapping_id: u64,
        point: [i32; 2],
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .context("mapping is retired or was never published")?;
        let screen = [
            i32::try_from(i64::from(mapping.origin[0]) + i64::from(point[0]))?,
            i32::try_from(i64::from(mapping.origin[1]) + i64::from(point[1]))?,
        ];
        let mut presented = None;
        for surface in &mapping.surfaces {
            if !surface.snapshot.window.contains(screen[0], screen[1]) {
                continue;
            }
            if surface.snapshot.id == self.root.id() {
                presented = Some(surface);
                break;
            }
            ensure!(
                !self.owned_receives_pointer(surface.snapshot.id, screen),
                "an owned surface covers the root"
            );
        }
        let presented = presented.context("pointer lies outside the captured window family")?;
        ensure!(
            presented.snapshot.enabled && presented.content.contains(screen[0], screen[1]),
            "topmost surface is disabled or pointer is outside its content area"
        );
        let live = self.root.snapshot()?;
        for member in self.visible() {
            if !self.owned_receives_pointer(member.target.id(), screen) {
                continue;
            }
            match member.target.snapshot() {
                Ok(snapshot) => {
                    ensure!(
                        !snapshot.window.contains(screen[0], screen[1]),
                        "an owned surface covers the root"
                    );
                }
                Err(
                    anyremote_windows_control::Error::Closed
                    | anyremote_windows_control::Error::StaleTarget,
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if !same_landing(&presented.snapshot, &live) {
            if live.id == presented.snapshot.id
                && live.owner == presented.snapshot.owner
                && live.visible
                && live.enabled
                && !live.minimized
                && live.maximized == presented.snapshot.maximized
            {
                return Err(anyremote_windows_control::Error::StaleGeometry)
                    .context("window frame changed before hit testing the presented point");
            }
            bail!("window family changed since the presented mapping");
        }
        let local = translate_point(point, mapping.origin, [live.client.left, live.client.top])?;
        let live_content = crate::window_frame::root_content_rect(&live);
        let live_x = live
            .client
            .left
            .checked_add(local.x)
            .context("hit x overflow")?;
        let live_y = live
            .client
            .top
            .checked_add(local.y)
            .context("hit y overflow")?;
        ensure!(
            live_content.contains(live_x, live_y),
            "hit point outside root content"
        );
        Ok((live, local))
    }

    /// For a captured press on its own root, the old foreground/input revision
    /// is not the authority, and click-through non-activating owned popups (such
    /// as hover preview cards or tooltips) appearing, floating under the drag
    /// trajectory, or disappearing in the window family do not steal capture
    /// from the root. Reject only if an owned surface that receives pointer
    /// input covers the pixel.
    /// Map a presented image-space touch or pen contact to physical host screen
    /// pixels. Opening `Down`/`Hover` contacts require the point to land inside
    /// a live captured surface of the window family (including nonclient caption
    /// bars so touch tab/window drags work naturally); continuing `Update`/`Up`/
    /// `Cancel` contacts track live root translation without dropping mid-swipe.
    pub fn pointer_screen(
        &self,
        mapping_id: u64,
        point: [i32; 2],
        require_in_family: bool,
    ) -> Result<anyremote_windows_control::ScreenPoint> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .or_else(|| (!require_in_family).then(|| self.mappings.back()).flatten())
            .context("mapping is retired or was never published")?;
        let base_x = i32::try_from(i64::from(mapping.origin[0]) + i64::from(point[0]))?;
        let base_y = i32::try_from(i64::from(mapping.origin[1]) + i64::from(point[1]))?;
        if require_in_family {
            let in_family = mapping
                .surfaces
                .iter()
                .any(|s| s.snapshot.enabled && s.snapshot.window.contains(base_x, base_y));
            ensure!(
                in_family,
                "pointer contact lies outside the captured window family"
            );
        }
        let (dx, dy) = if let Some(presented_root) = mapping
            .surfaces
            .iter()
            .find(|s| s.snapshot.id == self.root.id())
            && let Ok(live) = self.root.snapshot()
        {
            if require_in_family {
                ensure!(
                    live.visible && !live.minimized,
                    "pointer target window is hidden or minimized"
                );
            }
            (
                live.window
                    .left
                    .saturating_sub(presented_root.snapshot.window.left),
                live.window
                    .top
                    .saturating_sub(presented_root.snapshot.window.top),
            )
        } else {
            (0, 0)
        };
        Ok(anyremote_windows_control::ScreenPoint {
            x: base_x.saturating_add(dx),
            y: base_y.saturating_add(dy),
        })
    }

    pub fn source_landing_point(&self, mapping_id: u64, point: [i32; 2]) -> Result<ClientPoint> {
        let m = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .context("mapping is retired or was never published")?;
        let screen = [
            i32::try_from(i64::from(m.origin[0]) + i64::from(point[0]))?,
            i32::try_from(i64::from(m.origin[1]) + i64::from(point[1]))?,
        ];
        let mut presented = None;
        for surface in &m.surfaces {
            if !surface.snapshot.window.contains(screen[0], screen[1]) {
                continue;
            }
            if surface.snapshot.id == self.root.id() {
                presented = Some(surface);
                break;
            }
            ensure!(
                !self.owned_receives_pointer(surface.snapshot.id, screen),
                "an owned surface covers the root"
            );
        }
        let presented = presented.context("pointer lies outside the captured window family")?;
        ensure!(
            presented.snapshot.enabled && presented.snapshot.client.contains(screen[0], screen[1]),
            "topmost surface is disabled or pointer is in its nonclient area"
        );
        let live = self.root.snapshot()?;
        ensure!(
            live.foreground && same_landing(&presented.snapshot, &live),
            anyremote_windows_control::Error::StaleGeometry
        );
        for member in self.visible() {
            if !self.owned_receives_pointer(member.target.id(), screen) {
                continue;
            }
            match member.target.snapshot() {
                Ok(snapshot) => {
                    ensure!(
                        !snapshot.window.contains(screen[0], screen[1]),
                        "an owned surface covers the root"
                    );
                }
                Err(
                    anyremote_windows_control::Error::Closed
                    | anyremote_windows_control::Error::StaleTarget,
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let local = translate_point(point, m.origin, [live.client.left, live.client.top])?;
        ensure!(
            local.x >= 0
                && local.y >= 0
                && (local.x as u32) < live.client.width()
                && (local.y as u32) < live.client.height(),
            "landing outside source client"
        );
        Ok(local)
    }

    fn mapped_point(
        &self,
        mapping_id: u64,
        point: [i32; 2],
        allow_input_revision_drift: bool,
    ) -> Result<(WindowSnapshot, ClientPoint)> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .context("mapping is retired or was never published")?;
        let screen = [
            i32::try_from(i64::from(mapping.origin[0]) + i64::from(point[0]))?,
            i32::try_from(i64::from(mapping.origin[1]) + i64::from(point[1]))?,
        ];
        let surface = mapping
            .surfaces
            .iter()
            .find(|s| {
                s.snapshot.window.contains(screen[0], screen[1])
                    && (s.snapshot.id == self.root.id()
                        || self.owned_receives_pointer(s.snapshot.id, screen))
            })
            .or_else(|| {
                mapping
                    .surfaces
                    .iter()
                    .find(|s| s.snapshot.window.contains(screen[0], screen[1]))
            })
            .context("pointer lies outside the captured window family")?;
        let snapshot = &surface.snapshot;
        ensure!(
            snapshot.enabled && surface.content.contains(screen[0], screen[1]),
            "topmost surface is disabled or pointer is outside its content area"
        );
        match self.mapping_state(&mapping.surfaces)? {
            MappingState::Current => {}
            _ if snapshot.id == self.root.id() => {
                // Click-through non-activating owned popups (such as tab hover
                // cards or tooltips) appearing or disappearing elsewhere in the
                // window family do not invalidate input addressed to an
                // unchanged, unobstructed root pixel.
                let live = self.root.snapshot()?;
                ensure!(
                    member_is_current(snapshot, &live, allow_input_revision_drift),
                    "window family changed since the presented mapping"
                );
                for member in self.visible() {
                    if !self.owned_receives_pointer(member.target.id(), screen) {
                        continue;
                    }
                    match member.target.snapshot() {
                        Ok(owned) => {
                            ensure!(
                                !owned.window.contains(screen[0], screen[1]),
                                "window family changed since the presented mapping"
                            );
                        }
                        Err(
                            anyremote_windows_control::Error::Closed
                            | anyremote_windows_control::Error::StaleTarget,
                        ) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            _ => {
                // An unchanged interactive owned surface (such as a WinUI
                // dropdown popup) remains valid even if the owner root or a
                // sibling tooltip updated behind it, provided the target itself
                // is unchanged and no higher-z interactive surface covers the
                // pixel.
                let visible = self.visible();
                let Some(position) = visible
                    .iter()
                    .position(|member| member.target.id() == snapshot.id)
                else {
                    bail!("window family changed since the presented mapping");
                };
                let live = visible[position].target.snapshot()?;
                ensure!(
                    member_is_current(snapshot, &live, allow_input_revision_drift),
                    "window family changed since the presented mapping"
                );
                for member in &visible[..position] {
                    if member.target.id() != self.root.id()
                        && !self.owned_receives_pointer(member.target.id(), screen)
                    {
                        continue;
                    }
                    match member.target.snapshot() {
                        Ok(higher) => {
                            ensure!(
                                !higher.window.contains(screen[0], screen[1]),
                                "window family changed since the presented mapping"
                            );
                        }
                        Err(
                            anyremote_windows_control::Error::Closed
                            | anyremote_windows_control::Error::StaleTarget,
                        ) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok((
            snapshot.clone(),
            translate_point(
                point,
                mapping.origin,
                [snapshot.client.left, snapshot.client.top],
            )?,
        ))
    }

    /// A continuing press is bound to a single independent root. Its motion
    /// is anchored at DOWN and revalidated by the input controller directly
    /// against the live window. In a composed scene both the presented point
    /// and the native destination must belong to the original root.
    /// Return the presented snapshot when only the controller's stricter
    /// captured-translation check can admit this MOVE.
    pub fn drag_scene(
        &self,
        frame: HeldFrame<'_>,
        now: &WindowSnapshot,
        point: ClientPoint,
        check_root: impl FnOnce([i32; 2]) -> Result<()>,
        native_change: impl FnOnce(&WindowSnapshot) -> bool,
    ) -> Result<Option<&WindowSnapshot>> {
        let visible = self.visible();
        let m = self
            .mappings
            .iter()
            .find(|m| m.id == frame.id)
            .context("held motion mapping is no longer retained")?;
        let old_surface = m
            .surfaces
            .iter()
            .find(|s| s.snapshot.id == self.root.id())
            .context("held motion root is missing from the presented scene")?;
        let old = &old_surface.snapshot;
        ensure!(
            visible.iter().any(|s| s.target.id() == self.root.id()) && now.id == old.id,
            "held motion root or visible surfaces changed"
        );
        if visible.len() != 1 || m.surfaces.len() != 1 {
            let project = |s: &WindowSnapshot| -> Result<[i32; 2]> {
                Ok([
                    s.client
                        .left
                        .checked_add(point.x)
                        .context("held x overflow")?,
                    s.client
                        .top
                        .checked_add(point.y)
                        .context("held y overflow")?,
                ])
            };
            let [x, y] = project(old)?;
            let presented = m
                .surfaces
                .iter()
                .find(|s| s.snapshot.window.contains(x, y))
                .map(|s| &s.snapshot);
            let blocking_visible = visible
                .iter()
                .any(|member| member.target.id() != self.root.id() && !member.no_activate);
            let crosses_blocking_presented = presented.is_some_and(|s| {
                s.id != old.id
                    && self
                        .members
                        .iter()
                        .find(|member| member.target.id() == s.id)
                        .is_some_and(|member| !member.no_activate)
            });
            if blocking_visible || crosses_blocking_presented {
                let client_hit = old_surface.content.contains(x, y);
                // Diagnose both sides of this comparison from this admission. The
                // receiver and the surface painted at the destination can differ.
                let native = check_root(project(now)?);
                if !client_hit || presented.is_none_or(|s| s.id != old.id) || native.is_err() {
                    bail!(
                        "held motion crosses another surface (presented_client={client_hit}, presented_surface={}, native={})",
                        match presented {
                            Some(s) if s.id == old.id => "root",
                            Some(_) => "other",
                            None => "none",
                        },
                        native
                            .err()
                            .map_or_else(|| "root".to_string(), |err| err.to_string())
                    );
                }
            }
        }
        let activated = !old.foreground
            && frame
                .accepted_origin
                .is_some_and(|origin| origin.foreground && same_landing(old, origin));
        ensure!(
            (old.foreground || activated)
                && old.enabled
                && old.visible
                && !old.minimized
                && old.maximized == now.maximized,
            "held motion was presented for an ineligible root"
        );
        let location_check = !same_landing(old, now) && !native_change(old);
        ensure!(
            !location_check || frame.captured_translation,
            "held motion mapping changed (input {}->{}, position {}->{}, layout {}->{})",
            old.input_revision,
            now.input_revision,
            old.position_revision,
            now.position_revision,
            old.layout_revision,
            now.layout_revision
        );
        if !same_input(now, &self.root.snapshot()?) {
            return Err(anyremote_windows_control::Error::StateChanged.into());
        }
        Ok(location_check.then_some(old))
    }
}

fn owned_surface_receives_pointer(
    no_activate: bool,
    click_through: bool,
    native_hit: impl FnOnce() -> bool,
) -> bool {
    if !no_activate {
        return true;
    }
    if click_through {
        return false;
    }
    native_hit()
}

fn window_point_hits_hwnd(hwnd: HWND, screen: [i32; 2]) -> bool {
    // SAFETY: read-only hit test and parent-child relation check on a value
    // coordinate without sending window messages.
    unsafe {
        let hit = WindowFromPoint(POINT {
            x: screen[0],
            y: screen[1],
        });
        !hit.0.is_null() && (hit == hwnd || IsChild(hwnd, hit).as_bool())
    }
}

/// Updates a window-family scene's translation allowance and video tier.
/// Returns `Ok(None)` if unchanged, `Ok(Some(true))` when `allow_translation`
/// changed (requiring a `scene.revision` bump), or `Ok(Some(false))` when only
/// `video_tier` changed (policy-only update that must preserve `scene.revision`
/// so in-flight P-frames publish cleanly without forced IDRs).
fn apply_window_mode_update(
    scene: &mut SceneSpec,
    allow: Option<bool>,
    tier: VideoTier,
) -> Result<Option<bool>> {
    let SceneSource::WindowFamily {
        allow_translation,
        video_tier: current_tier,
        ..
    } = &mut scene.source
    else {
        anyhow::bail!("window stream requires a window family");
    };
    let translation_changed = allow.is_some_and(|next| *allow_translation != next);
    let tier_changed = *current_tier != tier;
    if !translation_changed && !tier_changed {
        return Ok(None);
    }
    if let Some(next) = allow {
        *allow_translation = next;
    }
    *current_tier = tier;
    Ok(Some(translation_changed))
}

fn same_visual_surface_spec(a: &SurfaceSpec, b: &SurfaceSpec) -> bool {
    a.window_id == b.window_id
        && a.hwnd == b.hwnd
        && a.pid == b.pid
        && a.thread_id == b.thread_id
        && a.dpi == b.dpi
        && a.visible == b.visible
        && a.enabled == b.enabled
        && a.minimized == b.minimized
        && a.foreground == b.foreground
        && a.geometry.position_revision == b.geometry.position_revision
        && a.geometry.layout_revision == b.geometry.layout_revision
        && a.geometry.window == b.geometry.window
        && a.geometry.client == b.geometry.client
        && a.geometry.capture_origin == b.geometry.capture_origin
}

fn same_visual_surface(old: &WindowSnapshot, live: &WindowSnapshot) -> bool {
    old.id == live.id
        && old.owner == live.owner
        && old.layout_matches(live)
        && old.window == live.window
        && old.client == live.client
        && old.position_revision == live.position_revision
        && old.visible == live.visible
        && old.enabled == live.enabled
        && old.minimized == live.minimized
        && old.maximized == live.maximized
        && old.foreground == live.foreground
}

fn same_input(a: &WindowSnapshot, b: &WindowSnapshot) -> bool {
    a.layout_matches(b)
        && a.input_revision == b.input_revision
        && a.position_revision == b.position_revision
        && a.visible == b.visible
        && a.enabled == b.enabled
        && a.minimized == b.minimized
        && a.foreground == b.foreground
}

fn member_is_current(
    old: &WindowSnapshot,
    live: &WindowSnapshot,
    allow_input_revision_drift: bool,
) -> bool {
    if allow_input_revision_drift {
        same_landing(old, live)
    } else {
        MappingState::member(old, live) == MappingState::Current
    }
}

/// Raw native `WindowSnapshot` geometry used strictly for internal IPC
/// lockstep checks (`SurfaceSpec` / `--media-worker`) before `bind_frame`
/// projects outbound wire content rectangles.
pub(crate) fn raw_geometry(snapshot: &WindowSnapshot, origin: [i32; 2]) -> Geometry {
    geometry_with_content(snapshot, snapshot.client, origin)
}

/// Outbound wire `Geometry` for an independent root window: `Geometry.client`
/// carries the presented/interactive root content rectangle (`⊇ native client`).
pub(crate) fn geometry(snapshot: &WindowSnapshot, origin: [i32; 2]) -> Geometry {
    geometry_with_content(
        snapshot,
        crate::window_frame::root_content_rect(snapshot),
        origin,
    )
}

/// Outbound wire `Geometry` for an owned non-root surface: `Geometry.client`
/// carries its visible DWM frame intersected with `window` (`⊇ native client`).
pub(crate) fn owned_geometry(snapshot: &WindowSnapshot, origin: [i32; 2]) -> Geometry {
    geometry_with_content(
        snapshot,
        crate::window_frame::owned_content_rect(snapshot),
        origin,
    )
}

fn geometry_with_content(
    snapshot: &WindowSnapshot,
    content: anyremote_windows_control::Rect,
    origin: [i32; 2],
) -> Geometry {
    Geometry {
        position_revision: snapshot.position_revision,
        layout_revision: snapshot.layout_revision,
        input_revision: snapshot.input_revision,
        window: [
            snapshot.window.left,
            snapshot.window.top,
            snapshot.window.right,
            snapshot.window.bottom,
        ],
        client: [content.left, content.top, content.right, content.bottom],
        capture_origin: origin,
    }
}

fn translate_point(
    point: [i32; 2],
    capture_origin: [i32; 2],
    client_origin: [i32; 2],
) -> Result<ClientPoint> {
    let offset = |axis: usize| {
        i32::try_from(
            i64::from(point[axis]) + i64::from(capture_origin[axis])
                - i64::from(client_origin[axis]),
        )
    };
    Ok(ClientPoint {
        x: offset(0)?,
        y: offset(1)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordinates_keep_negative_origins_and_reject_overflow() {
        let point = translate_point([40, 60], [-1912, -480], [-1908, -448]).unwrap();
        assert_eq!((point.x, point.y), (36, 28));
        assert!(translate_point([i32::MAX, 0], [i32::MAX, 0], [i32::MIN, 0]).is_err());
    }

    #[test]
    fn owned_pointer_admission_distinguishes_interactive_no_activate_popups_from_tooltips() {
        // Activating owned surfaces (dialogs, menus) always receive pointer input
        // without consulting WindowFromPoint.
        assert!(owned_surface_receives_pointer(false, false, || {
            panic!("activating surface should not need native hit test")
        }));
        assert!(owned_surface_receives_pointer(false, true, || {
            panic!("activating surface should not need native hit test")
        }));

        // WS_EX_NOACTIVATE + WS_EX_TRANSPARENT overlays (tooltips, hover cards)
        // never intercept pointer input.
        assert!(!owned_surface_receives_pointer(true, true, || {
            panic!("WS_EX_TRANSPARENT surface should bypass native hit test")
        }));

        // Interactive WS_EX_NOACTIVATE popups without WS_EX_TRANSPARENT
        // (e.g. WinUI Xaml_WindowedPopupClass dropdowns) follow native hit test.
        assert!(owned_surface_receives_pointer(true, false, || true));
        assert!(!owned_surface_receives_pointer(true, false, || false));
    }

    #[test]
    fn wheel_member_validation_tolerates_input_revision_drift_while_enforcing_geometry_and_eligibility()
     {
        use anyremote_windows_control::WindowTracker;
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
            },
            core::w,
        };

        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                // SAFETY: destroys the private hidden window owned by this test.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        let create_hidden = || {
            // SAFETY: private hidden STATIC window with no visibility or activation.
            HiddenWindow(unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    120,
                    120,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        };

        let stable_snapshot = |target: &TrackedWindow| {
            for _ in 0..32 {
                match target.snapshot() {
                    Ok(snap) => return snap,
                    Err(anyremote_windows_control::Error::StateChanged) => std::thread::yield_now(),
                    Err(err) => panic!("unexpected snapshot error: {err:?}"),
                }
            }
            panic!("snapshot did not stabilize");
        };

        let tracker = WindowTracker::new().unwrap();
        let w1 = create_hidden();
        let w2 = create_hidden();
        let t1 = tracker.track(w1.0).unwrap();
        let t2 = tracker.track(w2.0).unwrap();

        let mut base = stable_snapshot(&t1);
        base.visible = true;
        base.enabled = true;
        base.minimized = false;
        base.maximized = false;
        base.foreground = true;

        assert!(member_is_current(&base, &base, false));
        assert!(member_is_current(&base, &base, true));

        // Pure input_revision drift is rejected for strict pointer mapping but
        // tolerated for wheel mapping.
        let mut input_drift = base.clone();
        input_drift.input_revision += 1;
        assert!(!member_is_current(&base, &input_drift, false));
        assert!(member_is_current(&base, &input_drift, true));

        // Geometry, layout, visibility, enabled, minimized, maximized, owner,
        // and target-identity changes must all fail even for wheel mapping.
        let mut moved = base.clone();
        moved.position_revision += 1;
        assert!(!member_is_current(&base, &moved, true));

        let mut relayout = base.clone();
        relayout.layout_revision += 1;
        assert!(!member_is_current(&base, &relayout, true));

        let mut resized = base.clone();
        resized.client.right += 1;
        assert!(!member_is_current(&base, &resized, true));

        let mut hidden = base.clone();
        hidden.visible = false;
        assert!(!member_is_current(&base, &hidden, true));

        let mut disabled = base.clone();
        disabled.enabled = false;
        assert!(!member_is_current(&base, &disabled, true));

        let mut minimized = base.clone();
        minimized.minimized = true;
        assert!(!member_is_current(&base, &minimized, true));

        let mut maximized = base.clone();
        maximized.maximized = true;
        assert!(!member_is_current(&base, &maximized, true));

        let mut reowned = base.clone();
        reowned.owner = Some(w2.0);
        assert!(!member_is_current(&base, &reowned, true));

        let mut other_id = base.clone();
        other_id.id = t2.id();
        assert!(!member_is_current(&base, &other_id, true));

        // Foreground transition fails strict pointer mapping while wheel mapping
        // leaves foreground enforcement to InputController::wheel_geometry
        // (so unfocused HoverWheel can still scroll parked windows).
        let mut unfocused = base.clone();
        unfocused.foreground = false;
        assert!(!member_is_current(&base, &unfocused, false));
        assert!(member_is_current(&base, &unfocused, true));

        // Visual surface comparison tolerates pure non-geometric input_revision
        // drift (so in-flight frames are never discarded into spurious IDRs)
        // while rejecting every geometry, focus, visibility, or ownership change.
        assert!(same_visual_surface(&base, &input_drift));
        assert!(same_visual_surface_spec(
            &SurfaceSpec::from_snapshot(&base),
            &SurfaceSpec::from_snapshot(&input_drift),
        ));
        for changed in [
            &moved, &relayout, &resized, &hidden, &disabled, &minimized, &maximized, &other_id,
            &unfocused,
        ] {
            assert!(!same_visual_surface(&base, changed));
        }
        assert!(!same_visual_surface(&base, &reowned));
        assert!(!same_visual_surface_spec(
            &SurfaceSpec::from_snapshot(&base),
            &SurfaceSpec::from_snapshot(&moved),
        ));
        assert!(!same_visual_surface_spec(
            &SurfaceSpec::from_snapshot(&base),
            &SurfaceSpec::from_snapshot(&unfocused),
        ));
    }

    #[test]
    fn pure_video_tier_changes_preserve_scene_revision_while_translation_changes_refresh() {
        let mut scene = SceneSpec {
            identity: Attachment {
                id: 7,
                connection_id: 1,
                target: anyremote_session::ViewTarget::Window {
                    app_id: 1,
                    window_id: 10,
                },
            },
            revision: 5,
            capture_epoch: 1,
            source: SceneSource::WindowFamily {
                surfaces: Vec::new(),
                drag_visual: None,
                allow_translation: false,
                preserve_alpha: false,
                video_tier: VideoTier::Occluded,
            },
        };

        // Pure tier promotion (Occluded -> Active) keeps scene.revision intact.
        assert_eq!(
            apply_window_mode_update(&mut scene, None, VideoTier::Active).unwrap(),
            Some(false)
        );
        assert_eq!(scene.revision, 5);
        assert_eq!(
            apply_window_mode_update(&mut scene, Some(false), VideoTier::Active).unwrap(),
            None
        );
        // Active -> Background via set_active_mode without translation change also preserves revision.
        assert_eq!(
            apply_window_mode_update(&mut scene, Some(false), VideoTier::Background).unwrap(),
            Some(false)
        );
        assert_eq!(scene.revision, 5);
        // Changing allow_translation requires a revision bump (refresh).
        assert_eq!(
            apply_window_mode_update(&mut scene, Some(true), VideoTier::Active).unwrap(),
            Some(true)
        );
    }
}
