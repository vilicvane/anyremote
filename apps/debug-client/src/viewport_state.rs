//! Serializes changes to the active source window's viewport. Input waits for
//! both the host's native result and presentation of a matching capture.
#![cfg_attr(all(test, not(windows)), allow(dead_code))]
use crate::viewport::LocalViewport;
use anyremote_session::WindowInfo;
use anyremote_session::media::VideoHeader;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub attachment: u64,
    pub root: u64,
}

pub(crate) struct Restoration {
    pub target: Target,
    pub wire: Option<u64>,
    pub failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenStep {
    Restore,
    Configure,
    Wait,
}

/// The shell's minimized rectangle is not an APP viewport. Wait for the
/// source to publish an actual visible client before deriving its size.
pub(crate) fn open_step(
    window: &WindowInfo,
    opening: bool,
    refocus: bool,
    waiting: Option<&Restoration>,
) -> OpenStep {
    let [left, top, right, bottom] = window.geometry.client;
    let drawable = window.visible && !window.minimized && left < right && top < bottom;
    if drawable && (opening || waiting.is_some()) {
        return OpenStep::Configure;
    }
    if !drawable && (opening || refocus) && waiting.is_none_or(|r| r.wire.is_none()) {
        return OpenStep::Restore;
    }
    OpenStep::Wait
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pending {
    pub wire: u64,
    pub target: Target,
    pub viewport: LocalViewport,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameFloor {
    pub target: Target,
    pub mapping: u64,
}

impl FrameFloor {
    fn admits(self, frame: &VideoHeader) -> bool {
        self.target.attachment == frame.attachment
            && frame.mapping_id >= self.mapping
            && frame
                .mapping
                .window()
                .is_some_and(|(root, _, _)| root == self.target.root)
    }
}

/// A retained HWND can reuse a host layout on selection. Keyboard authority
/// is acquired separately, after checking the frame actually on that surface.
#[derive(Clone, Copy)]
pub(crate) struct ConfirmedLayout {
    pub floor: FrameFloor,
    pub local: LocalViewport,
    pub source_size: [u32; 2],
    pub window_dpi: u32,
    pub monitor_dpi: u32,
}

impl ConfirmedLayout {
    pub fn matches(
        &self,
        target: Target,
        local: Option<LocalViewport>,
        window: &WindowInfo,
        frame: Option<&VideoHeader>,
    ) -> bool {
        let Some(frame) = frame else { return false };
        let Some((_, geometry, _)) = frame.mapping.window() else {
            return false;
        };
        let [l, t, r, b] = window.geometry.client;
        self.floor.target == target
            && self.floor.admits(frame)
            && window.window_id == target.root
            && window.visible
            && !window.minimized
            && local == Some(self.local)
            && window.dpi == self.window_dpi
            && window.monitor_dpi == self.monitor_dpi
            && r > l
            && b > t
            && [r.abs_diff(l), b.abs_diff(t)] == self.source_size
            && geometry.layout_revision == window.geometry.layout_revision
            && geometry.client == window.geometry.client
    }
}

/// Control and video arrive on separate streams. Keep at most the latest
/// decoded picture while the host's capture barrier is still unknown.
pub(crate) enum Presentation {
    Unrestricted,
    Wait,
    From(FrameFloor),
}

impl Presentation {
    pub fn take_ready<T>(
        self,
        latest: &mut Option<T>,
        header: impl FnOnce(&T) -> &VideoHeader,
    ) -> Option<T> {
        match self {
            Self::Unrestricted => latest.take(),
            Self::Wait => None,
            Self::From(floor) => latest.take().filter(|frame| floor.admits(header(frame))),
        }
    }
}

#[derive(Default)]
pub(crate) struct ViewportState {
    pub pending: Option<Pending>,
    queued: Option<LocalViewport>,
    floor: Option<FrameFloor>,
    waiting_frame: bool,
    failed: bool,
}

impl ViewportState {
    /// Only native GUI intents coalesce. Script requests retain their own
    /// completion identity and are rejected while a command is in flight.
    pub fn queue(&mut self, latest: LocalViewport) {
        self.queued = self
            .pending
            .and_then(|p| (p.viewport != latest).then_some(latest));
    }

    pub fn sent(&mut self, pending: Pending) {
        self.pending = Some(pending);
        self.waiting_frame = false;
        self.failed = false;
    }

    pub fn replied(&mut self, wire: u64) -> Option<(Pending, Option<LocalViewport>)> {
        if !self.pending.is_some_and(|p| p.wire == wire) {
            return None;
        }
        Some((self.pending.take()?, self.queued.take()))
    }

    pub fn wait_for(&mut self, floor: FrameFloor) {
        self.floor = Some(floor);
        self.waiting_frame = true;
    }

    pub fn rejected(&mut self) {
        self.failed = true;
    }
    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn presented(&mut self, header: &VideoHeader) -> bool {
        if self.pending.is_none()
            && self.waiting_frame
            && self.floor.is_some_and(|f| f.admits(header))
        {
            self.waiting_frame = false;
            true
        } else {
            false
        }
    }

    pub fn blocked(&self) -> bool {
        self.pending.is_some() || self.waiting_frame || self.failed
    }

    pub fn presentation_for(
        &self,
        target: Option<anyremote_session::ViewTarget>,
        restoring: bool,
    ) -> Presentation {
        match target {
            Some(anyremote_session::ViewTarget::Desktop { .. }) => Presentation::Unrestricted,
            Some(anyremote_session::ViewTarget::Window { .. }) => {
                self.mapped_presentation(restoring)
            }
            None => Presentation::Wait,
        }
    }

    fn mapped_presentation(&self, restoring: bool) -> Presentation {
        match self.floor {
            Some(floor) if !restoring && self.pending.is_none() && !self.failed => {
                Presentation::From(floor)
            }
            _ => Presentation::Wait,
        }
    }

    pub fn permits(&self, header: Option<&VideoHeader>, require_viewport: bool) -> bool {
        !self.blocked()
            && self
                .floor
                .map_or(!require_viewport, |f| header.is_some_and(|h| f.admits(h)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::header;

    #[test]
    fn reselect_reuses_only_the_presented_layout_of_the_same_live_window() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let local = LocalViewport {
            size: [150, 150],
            dpi: 144,
        };
        // A shared remote display may retain 96 DPI for a 144 DPI client.
        let layout = ConfirmedLayout {
            floor: FrameFloor { target, mapping: 8 },
            local,
            source_size: [100, 100],
            window_dpi: 96,
            monitor_dpi: 96,
        };
        let mut window = crate::test_support::window(false, 1);
        let frame = header(9, 1);
        let fits = |target, local, window: &WindowInfo, frame| {
            layout.matches(target, local, window, frame)
        };
        assert!(fits(target, Some(local), &window, Some(&frame)));
        assert!(!fits(
            Target {
                attachment: 11,
                ..target
            },
            Some(local),
            &window,
            Some(&frame)
        ));
        assert!(!fits(
            target,
            Some(LocalViewport { dpi: 192, ..local }),
            &window,
            Some(&frame)
        ));
        assert!(!fits(
            target,
            Some(LocalViewport {
                size: [160, 160],
                ..local
            }),
            &window,
            Some(&frame)
        ));
        assert!(!fits(target, None, &window, Some(&frame)));
        assert!(!fits(target, Some(local), &window, None));
        let stale = header(7, 1);
        assert!(!fits(target, Some(local), &window, Some(&stale)));
        window.monitor_dpi = 120;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
        window.monitor_dpi = 96;
        window.geometry.layout_revision += 1;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
        window.geometry.layout_revision -= 1;
        window.minimized = true;
        assert!(!fits(target, Some(local), &window, Some(&frame)));
    }

    #[test]
    fn mapped_pixels_wait_for_native_ack_even_when_only_dpi_changes() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let mut viewport = ViewportState::default();
        let mut latest = Some(header(3, 1));
        let take = |state: &ViewportState, latest: &mut Option<VideoHeader>| {
            state.mapped_presentation(false).take_ready(latest, |h| h)
        };
        // First media may arrive before the local HWND submits its viewport.
        assert!(!viewport.permits(latest.as_ref(), true));
        assert!(take(&viewport, &mut latest).is_none());
        assert!(latest.is_some());
        for (wire, dpi, floor) in [(1, 144, 4), (2, 192, 5)] {
            viewport.sent(Pending {
                wire,
                target,
                viewport: LocalViewport {
                    size: [800, 500],
                    dpi,
                },
            });
            assert!(take(&viewport, &mut latest).is_none());
            latest = Some(header(floor, 1));
            assert!(take(&viewport, &mut latest).is_none());
            // The source may go idle after this frame. The ACK must unlock that
            // same decoded image without requiring another captured frame.
            viewport.replied(wire).unwrap();
            viewport.wait_for(FrameFloor {
                target,
                mapping: floor,
            });
            assert!(
                viewport
                    .mapped_presentation(true)
                    .take_ready(&mut latest, |h| h)
                    .is_none()
            );
            let visible = take(&viewport, &mut latest).unwrap();
            assert!(viewport.presented(&visible));
            assert!(viewport.permits(Some(&visible), true));
            latest = Some(header(floor - 1, 1));
            assert!(take(&viewport, &mut latest).is_none());
            assert!(latest.is_none());
        }
        viewport.rejected();
        latest = Some(header(6, 1));
        assert!(take(&viewport, &mut latest).is_none());
    }

    #[test]
    fn minimized_open_activates_once_and_sizes_only_from_restored_source() {
        let mut window = crate::test_support::window(true, 1);
        window.minimized = true;
        window.visible = false;
        window.geometry.client = [-32000, -32000, -31900, -31900];
        assert_eq!(open_step(&window, true, true, None), OpenStep::Restore);
        let mut restore = Restoration {
            target: Target {
                attachment: 10,
                root: 20,
            },
            wire: Some(4),
            failed: false,
        };
        assert_eq!(
            open_step(&window, false, true, Some(&restore)),
            OpenStep::Wait
        );
        restore.wire = None;
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Wait
        );
        assert_eq!(
            open_step(&window, false, true, Some(&restore)),
            OpenStep::Restore
        );
        window.visible = true;
        window.minimized = false;
        window.geometry.client = [80, 140, 80, 140];
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Wait
        );
        window.geometry.client = [80, 140, 880, 640];
        assert_eq!(
            open_step(&window, false, false, Some(&restore)),
            OpenStep::Configure
        );
        assert_eq!(open_step(&window, false, false, None), OpenStep::Wait);
    }

    #[test]
    fn only_latest_viewport_is_sent_and_old_pixels_cannot_resume_input() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let v = |dpi| LocalViewport {
            size: [800, 500],
            dpi,
        };
        let mut s = ViewportState::default();
        s.sent(Pending {
            wire: 1,
            target,
            viewport: v(96),
        });
        s.queue(v(144));
        s.queue(v(192));
        assert!(s.replied(9).is_none());
        assert!(s.blocked());
        let (_, next) = s.replied(1).unwrap();
        assert_eq!(next, Some(v(192)));
        s.sent(Pending {
            wire: 2,
            target,
            viewport: next.unwrap(),
        });
        assert!(s.replied(1).is_none());
        s.replied(2).unwrap();
        s.wait_for(FrameFloor { target, mapping: 5 });
        let mut old = header(4, 1);
        assert!(!s.presented(&old));
        old.mapping_id = 5;
        old.attachment = 11;
        assert!(!s.presented(&old));
        let good = header(6, 1);
        assert!(s.presented(&good));
        assert!(s.permits(Some(&good), true));
        assert!(!s.permits(Some(&old), true));
    }

    #[test]
    fn failure_and_queued_changes_require_a_new_ack_and_a_frame_for_this_root() {
        let target = Target {
            attachment: 10,
            root: 20,
        };
        let spec = LocalViewport {
            size: [700, 400],
            dpi: 144,
        };
        let mut s = ViewportState::default();
        s.sent(Pending {
            wire: 1,
            target,
            viewport: spec,
        });
        s.queue(LocalViewport { dpi: 192, ..spec });
        s.queue(spec);
        assert!(s.replied(1).unwrap().1.is_none());
        s.rejected();
        let good = header(10, 1);
        assert!(!s.presented(&good));
        assert!(!s.permits(Some(&good), true));
        s.sent(Pending {
            wire: 2,
            target,
            viewport: spec,
        });
        s.replied(2).unwrap();
        s.wait_for(FrameFloor {
            target,
            mapping: 10,
        });
        let mut wrong = good.clone();
        if let anyremote_session::media::ViewMapping::Window { window_id, .. } = &mut wrong.mapping
        {
            *window_id += 1;
        }
        assert!(!s.presented(&wrong));
        assert!(s.presented(&good));
        assert!(!s.presented(&good));
        assert!(s.permits(Some(&good), true));
    }
}
