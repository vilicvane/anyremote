//! Parent-owned monitor identity and published pointer mappings; no capture resources.
use crate::{
    media_ipc::{MonitorSpec, SceneSource, SceneSpec},
    media_process::MediaProcess,
    native,
};
use anyhow::{Context, Result, ensure};
use anyremote_session::{Attachment, ServerEvent, ViewTarget, media::VideoFrame};
use anyremote_windows_control::{DisplaySnapshot, TrackedDisplay};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

const MAP_HISTORY: usize = 64;

struct Mapping {
    id: u64,
    snapshot: DisplaySnapshot,
}

pub(crate) struct DesktopStream {
    identity: Attachment,
    target: TrackedDisplay,
    scene: SceneSpec,
    next_mapping: u64,
    mappings: VecDeque<Mapping>,
    media: Rc<RefCell<MediaProcess>>,
    diagnostics: bool,
}

impl DesktopStream {
    pub fn new(
        identity: Attachment,
        target: &TrackedDisplay,
        media: Rc<RefCell<MediaProcess>>,
        diagnostics: bool,
    ) -> Result<Self> {
        ensure!(
            identity.target
                == (ViewTarget::Desktop {
                    display_id: target.id().value()
                }),
            "desktop attachment target differs"
        );
        let spec = MonitorSpec::from_snapshot(&target.snapshot()?);
        spec.mapping()?;
        let scene = SceneSpec {
            identity: identity.clone(),
            revision: 1,
            capture_epoch: 0,
            source: SceneSource::Monitor {
                spec,
                paused: false,
            },
        };
        media.borrow_mut().set_scene(Some(scene.clone()))?;
        Ok(Self {
            identity,
            target: target.clone(),
            scene,
            next_mapping: 1,
            mappings: VecDeque::new(),
            media,
            diagnostics,
        })
    }

    pub fn trace(&self, stage: &str) {
        if self.diagnostics {
            native::trace(stage, Some(self.identity.id));
        }
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        let SceneSource::Monitor {
            paused: current, ..
        } = &mut self.scene.source
        else {
            unreachable!()
        };
        if *current == paused {
            return Ok(());
        }
        // Keep `scene.revision` unchanged so any already-in-flight encode
        // drains its wire credit cleanly instead of tripping revision-mismatch
        // keyframe requests during pause.
        *current = paused;
        self.media.borrow_mut().set_scene(Some(self.scene.clone()))
    }

    pub fn observe(&self) -> Result<DisplaySnapshot> {
        let snapshot = self.target.snapshot()?;
        let SceneSource::Monitor { spec, .. } = &self.scene.source else {
            unreachable!()
        };
        ensure!(
            MonitorSpec::from_snapshot(&snapshot) == *spec,
            "display topology changed"
        );
        Ok(snapshot)
    }

    pub fn invalidated(&self, revision: u64) -> bool {
        // A monitor's closed source is terminal. Never recreate native
        // capture automatically after a source/topology invalidation.
        revision == self.scene.revision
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

    pub fn sent(&mut self, delivered: bool) {
        if let Err(error) = self.media.borrow_mut().sent(self.identity.id, delivered) {
            crate::diagnostic!("media credit: {error:#}");
        }
    }

    pub fn last_mapping_id(&self) -> u64 {
        self.next_mapping - 1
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
            Ok(Some(event)) => Ok(Some((event, frame))),
            other => {
                self.sent(false);
                other.map(|_| None)
            }
        }
    }

    fn bind_frame(&mut self, revision: u64, frame: &mut VideoFrame) -> Result<Option<ServerEvent>> {
        if revision != self.scene.revision {
            return Ok(None);
        }
        let snapshot = self.observe()?;
        let mapping = MonitorSpec::from_snapshot(&snapshot).mapping()?;
        if frame.header.mapping != mapping {
            return Ok(None);
        }
        frame.validate()?;
        let mapping_id = self.next_mapping;
        self.next_mapping = self
            .next_mapping
            .checked_add(1)
            .context("mapping identity exhausted")?;
        frame.header.mapping_id = mapping_id;
        self.mappings.push_back(Mapping {
            id: mapping_id,
            snapshot,
        });
        while self.mappings.len() > MAP_HISTORY {
            self.mappings.pop_front();
        }
        Ok(Some(ServerEvent::Mapping {
            root_drag: None,
            root_resize: None,
            attachment: self.identity.id,
            mapping_id,
            mapping,
            size: frame.header.size,
        }))
    }

    /// Returns physical screen coordinates, not a window's client coordinates.
    pub fn pointer(&self, mapping_id: u64, point: [i32; 2]) -> Result<(DisplaySnapshot, [i32; 2])> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .context("mapping is retired or was never published")?;
        let current = self.target.snapshot()?;
        ensure!(
            MonitorSpec::from_snapshot(&current) == MonitorSpec::from_snapshot(&mapping.snapshot),
            "display changed since the presented mapping"
        );
        let bounds = MonitorSpec::from_snapshot(&current).bounds;
        Ok((current, screen_point(bounds, point)?))
    }

    /// Map a touch/pen contact to physical display pixels, clamping continuing
    /// `Update`/`Up`/`Cancel` swipes cleanly to monitor bounds instead of
    /// stranding an active contact when a finger drags past the bezel.
    pub fn pointer_contact(
        &self,
        mapping_id: u64,
        point: [i32; 2],
        require_inside: bool,
    ) -> Result<(DisplaySnapshot, [i32; 2])> {
        let mapping = self
            .mappings
            .iter()
            .find(|m| m.id == mapping_id)
            .or_else(|| (!require_inside).then(|| self.mappings.back()).flatten())
            .context("mapping is retired or was never published")?;
        let current = self.target.snapshot()?;
        if require_inside {
            ensure!(
                MonitorSpec::from_snapshot(&current)
                    == MonitorSpec::from_snapshot(&mapping.snapshot),
                "display changed since the presented mapping"
            );
        }
        let bounds = MonitorSpec::from_snapshot(&current).bounds;
        let max_x = bounds[2].saturating_sub(bounds[0]).saturating_sub(1).max(0);
        let max_y = bounds[3].saturating_sub(bounds[1]).saturating_sub(1).max(0);
        let clamped = if require_inside {
            point
        } else {
            [point[0].clamp(0, max_x), point[1].clamp(0, max_y)]
        };
        Ok((current, screen_point(bounds, clamped)?))
    }
}

impl Drop for DesktopStream {
    fn drop(&mut self) {
        if let Err(error) = self.media.borrow_mut().set_scene(None) {
            crate::diagnostic!("media retirement: {error:#}");
        }
    }
}

fn screen_point(bounds: [i32; 4], point: [i32; 2]) -> Result<[i32; 2]> {
    let mut screen = [0; 2];
    for axis in 0..2 {
        ensure!(
            point[axis] >= 0
                && i64::from(point[axis]) < i64::from(bounds[axis + 2]) - i64::from(bounds[axis]),
            "pointer lies outside the captured display"
        );
        screen[axis] = i32::try_from(i64::from(bounds[axis]) + i64::from(point[axis]))?;
    }
    Ok(screen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_coordinates_preserve_negative_origin_and_exclude_edges() {
        assert_eq!(
            screen_point([-1920, -200, 0, 880], [1919, 1079]).unwrap(),
            [-1, 879]
        );
        for point in [[-1, 0], [1920, 0], [0, 1080]] {
            assert!(screen_point([-1920, -200, 0, 880], point).is_err());
        }
    }
}
