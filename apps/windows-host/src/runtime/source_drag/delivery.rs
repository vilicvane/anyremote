//! The single ordered account of native input delivered for one accepted press.
//!
//! A source pointer, a mapped destination and an authorized workspace pixel are
//! different routes, but only one of them can be the last native delivery. A
//! release never combines state retained by two routes.
use super::*;
use anyremote_windows_control::ScreenPoint;
use terminal_translation::Submitted;

// An immediate UP in the same burst as the MOVE can reach the system broker
// before the new root handles DragOver. A stationary 80 ms on the paired
// 200%-DPI displays allowed the identical drop to complete. Bound this final
// dispatch interval without blocking input, media, or cancellation.
pub(super) const DROP_DISPATCH_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkspaceMotion {
    pub(super) signed: [i32; 2],
    pub(super) attachment: Option<u64>,
    pub(super) point: ScreenPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MappedLanding {
    pub(super) attachment: u64,
    pub(super) point: ScreenPoint,
}

enum Delivery {
    Source(Submitted),
    Mapped(MappedLanding),
    Workspace(WorkspaceMotion),
    ThreadDrag(ScreenPoint),
}

#[derive(Default)]
pub(super) struct DeliveryLedger {
    last: Option<Delivery>,
    // SendInput can move the cursor before the destination application has
    // dispatched its DragEnter/DragOver. This is a one-shot deadline for UP,
    // scoped to the last changed pixel of a different mapped root.
    destination_dispatch: Option<Instant>,
}

impl DeliveryLedger {
    pub(super) fn source(&self) -> Option<&Submitted> {
        match &self.last {
            Some(Delivery::Source(submitted)) => Some(submitted),
            _ => None,
        }
    }

    pub(super) fn workspace_motion(&self) -> Option<&WorkspaceMotion> {
        match &self.last {
            Some(Delivery::Workspace(motion)) => Some(motion),
            _ => None,
        }
    }

    pub(super) fn mapped_point(&self) -> Option<ScreenPoint> {
        match self.last {
            Some(Delivery::Mapped(landing)) => Some(landing.point),
            _ => None,
        }
    }

    pub(super) fn is_thread_drag(&self) -> bool {
        matches!(self.last, Some(Delivery::ThreadDrag(_)))
    }

    pub(super) fn last_submitted_point(&self) -> Option<ScreenPoint> {
        match &self.last {
            Some(Delivery::Source(submitted)) => Some(submitted.point),
            Some(Delivery::Mapped(landing)) => Some(landing.point),
            Some(Delivery::Workspace(motion)) => Some(motion.point),
            Some(Delivery::ThreadDrag(point)) => Some(*point),
            None => None,
        }
    }

    #[cfg(test)]
    fn has_landing(&self) -> bool {
        self.last.is_some()
    }

    pub(super) fn outside(&self, source: u64) -> bool {
        match &self.last {
            Some(Delivery::Source(_)) | None => false,
            Some(Delivery::Mapped(_)) | Some(Delivery::ThreadDrag(_)) => true,
            Some(Delivery::Workspace(motion)) => motion.attachment != Some(source),
        }
    }

    /// A native attempt which submits nothing must not leave an older endpoint
    /// available to a later release.
    pub(super) fn clear(&mut self) {
        self.last = None;
        self.destination_dispatch = None;
    }

    /// The source route replaces every external route. An already delivered
    /// source endpoint remains the only release candidate.
    pub(super) fn return_to_source(&mut self) {
        if !matches!(self.last, Some(Delivery::Source(_))) {
            self.last = None;
        }
        self.destination_dispatch = None;
    }

    pub(super) fn record_source(&mut self, submitted: Submitted) {
        self.last = Some(Delivery::Source(submitted));
        self.destination_dispatch = None;
    }

    pub(super) fn record_mapped(&mut self, landing: MappedLanding) {
        self.last = Some(Delivery::Mapped(landing));
        self.destination_dispatch = None;
    }

    pub(super) fn record_thread_drag(&mut self, point: ScreenPoint) {
        self.last = Some(Delivery::ThreadDrag(point));
        self.destination_dispatch = None;
    }

    pub(super) fn record_workspace(&mut self, source: u64, motion: WorkspaceMotion, now: Instant) {
        let changed = !matches!(
            self.last,
            Some(Delivery::Workspace(last))
                if last.attachment == motion.attachment && last.point == motion.point
        );
        if changed {
            self.destination_dispatch = motion
                .attachment
                .filter(|id| *id != source)
                .map(|_| now + DROP_DISPATCH_INTERVAL);
        }
        self.last = Some(Delivery::Workspace(motion));
    }

    pub(super) fn take_mapped(&mut self) -> Option<MappedLanding> {
        self.destination_dispatch = None;
        match self.last {
            Some(Delivery::Mapped(landing)) => {
                self.last = None;
                Some(landing)
            }
            _ => None,
        }
    }

    pub(super) fn check_workspace_release(
        &self,
        request: &InputRequest,
        down: RequestId,
        release: &WorkspaceMotion,
        now: Instant,
        source_capture: impl FnOnce() -> bool,
    ) -> Result<()> {
        ensure!(
            self.workspace_motion() == Some(release),
            "workspace release differs from the last ordered movement"
        );
        if self.dispatch_for(request, down).is_some_and(|at| now < at) && !source_capture() {
            return Err(deferred::awaiting_drop_target());
        }
        Ok(())
    }

    pub(super) fn dispatch_for(&self, request: &InputRequest, down: RequestId) -> Option<Instant> {
        let sample = request.gesture?;
        let target = sample.over?.attachment;
        if !matches!(
            request.command,
            InputCommand::Button {
                button: anyremote_session::Button::Left,
                down: false,
                ..
            }
        ) || sample.press != down
            || target == request.attachment
            || self.workspace_motion()?.attachment != Some(target)
        {
            return None;
        }
        self.destination_dispatch
    }

    pub(super) fn take_dispatch_wake(
        &mut self,
        request: &InputRequest,
        down: RequestId,
        now: Instant,
    ) -> bool {
        if self
            .dispatch_for(request, down)
            .is_some_and(|deadline| now >= deadline)
        {
            self.destination_dispatch = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::{MappedPointerPoint, PointerGestureSample};

    fn workspace(attachment: Option<u64>, point: ScreenPoint) -> WorkspaceMotion {
        WorkspaceMotion {
            signed: [4945, 154],
            attachment,
            point,
        }
    }

    #[test]
    fn every_routing_change_replaces_the_previous_delivered_landing() {
        let now = Instant::now();
        let mut ledger = DeliveryLedger::default();
        let source = 2;
        let target = ScreenPoint { x: 1105, y: 154 };

        assert!(!ledger.outside(source));
        ledger.record_workspace(source, workspace(None, target), now);
        assert!(ledger.outside(source));
        assert_eq!(ledger.mapped_point(), None);

        ledger.record_mapped(MappedLanding {
            attachment: 1,
            point: target,
        });
        assert_eq!(ledger.workspace_motion(), None);
        assert_eq!(ledger.mapped_point(), Some(target));
        assert!(ledger.outside(source));

        ledger.record_workspace(source, workspace(Some(source), target), now);
        assert!(!ledger.outside(source));
        assert_eq!(ledger.mapped_point(), None);
        assert_eq!(ledger.destination_dispatch, None);

        ledger.record_mapped(MappedLanding {
            attachment: 1,
            point: target,
        });
        assert_eq!(
            ledger.take_mapped(),
            Some(MappedLanding {
                attachment: 1,
                point: target,
            })
        );
        assert_eq!(ledger.take_mapped(), None);
    }

    #[test]
    fn returning_to_the_source_erases_a_stale_release_candidate() {
        let mut ledger = DeliveryLedger::default();
        ledger.record_mapped(MappedLanding {
            attachment: 1,
            point: ScreenPoint { x: 20, y: 30 },
        });
        ledger.clear();
        assert_eq!(ledger.mapped_point(), None);
        assert_eq!(ledger.workspace_motion(), None);
        assert!(ledger.source().is_none());
        assert_eq!(ledger.destination_dispatch, None);
        assert!(!ledger.outside(2));
    }

    #[test]
    fn an_unsubmitted_attempt_cannot_release_the_previous_endpoint() {
        let mut ledger = DeliveryLedger::default();
        ledger.record_mapped(MappedLanding {
            attachment: 1,
            point: ScreenPoint { x: 20, y: 30 },
        });
        ledger.clear();
        assert!(!ledger.has_landing());
        assert_eq!(ledger.take_mapped(), None);
    }

    #[test]
    fn immediate_up_after_crossing_a_gap_waits_for_the_final_target_pixel() {
        let start = Instant::now();
        let press = RequestId::new(8).unwrap();
        let source = 2;
        let target = 1;
        let target_pixel = ScreenPoint { x: 1105, y: 154 };
        let signed = [4945, 154];
        let mut ledger = DeliveryLedger::default();
        let req = InputRequest {
            id: RequestId::new(1480).unwrap(),
            attachment: source,
            observe_root_drag: None,
            observe_root_resize: false,
            gesture: Some(PointerGestureSample {
                press,
                over: Some(MappedPointerPoint {
                    attachment: target,
                    mapping_id: 55,
                    point: [200, 30],
                }),
            }),
            command: InputCommand::Button {
                epoch: 3,
                mapping_id: 12,
                point: signed,
                button: anyremote_session::Button::Left,
                down: false,
            },
        };
        ledger.record_workspace(
            source,
            workspace(None, ScreenPoint { x: 4945, y: 154 }),
            start,
        );
        ledger.record_workspace(source, workspace(Some(target), target_pixel), start);
        let final_point = || workspace(Some(target), target_pixel);

        assert!(
            ledger
                .check_workspace_release(&req, press, &final_point(), start, || false)
                .is_err()
        );
        assert!(
            ledger
                .check_workspace_release(&req, press, &final_point(), start, || true)
                .is_ok()
        );

        // A duplicate final MOVE must not restart the timer. The native
        // landing still has to match after the delay has elapsed.
        let deadline = ledger.dispatch_for(&req, press).unwrap();
        assert!(deadline > start);
        ledger.record_workspace(source, final_point(), deadline - Duration::from_nanos(1));
        assert_eq!(ledger.dispatch_for(&req, press), Some(deadline));
        assert!(
            ledger
                .check_workspace_release(&req, press, &final_point(), deadline, || false)
                .is_ok()
        );
        let different = workspace(Some(target), ScreenPoint { x: 1105, y: 155 });
        assert!(
            ledger
                .check_workspace_release(&req, press, &different, deadline, || false)
                .is_err()
        );

        // The same physical pixel can belong to another overlapping mapping.
        ledger.record_workspace(source, workspace(Some(3), target_pixel), deadline);
        assert!(
            ledger
                .check_workspace_release(&req, press, &final_point(), deadline, || false)
                .is_err()
        );
    }

    #[test]
    fn dispatch_wake_follows_only_the_submitted_cross_window_release() {
        let down = RequestId::new(8).unwrap();
        let at = Instant::now() + DROP_DISPATCH_INTERVAL;
        let mut ledger = DeliveryLedger::default();
        ledger.record_workspace(
            1,
            WorkspaceMotion {
                signed: [660, 20],
                attachment: Some(2),
                point: ScreenPoint { x: 220, y: 80 },
            },
            at - DROP_DISPATCH_INTERVAL,
        );
        let mut req = InputRequest {
            id: RequestId::new(11).unwrap(),
            attachment: 1,
            gesture: Some(PointerGestureSample {
                press: down,
                over: Some(MappedPointerPoint {
                    attachment: 2,
                    mapping_id: 13,
                    point: [28, 20],
                }),
            }),
            observe_root_drag: None,
            observe_root_resize: false,
            command: InputCommand::Button {
                epoch: 3,
                mapping_id: 12,
                point: [660, 20],
                button: anyremote_session::Button::Left,
                down: false,
            },
        };
        assert_eq!(ledger.dispatch_for(&req, down), Some(at));
        req.gesture
            .as_mut()
            .unwrap()
            .over
            .as_mut()
            .unwrap()
            .attachment = 1;
        assert_eq!(ledger.dispatch_for(&req, down), None);
        req.gesture.as_mut().unwrap().over = None;
        assert_eq!(ledger.dispatch_for(&req, down), None);
    }

    #[test]
    fn sibling_handoff_preserves_last_submitted_endpoint_across_routes() {
        let now = Instant::now();
        let mut ledger = DeliveryLedger::default();
        assert_eq!(ledger.last_submitted_point(), None);

        let workspace_pt = ScreenPoint { x: 520, y: 280 };
        ledger.record_workspace(1, workspace(Some(1), workspace_pt), now);
        assert_eq!(ledger.last_submitted_point(), Some(workspace_pt));

        let sibling_pt = ScreenPoint { x: 640, y: 360 };
        ledger.record_thread_drag(sibling_pt);
        assert!(ledger.is_thread_drag());
        assert_eq!(ledger.last_submitted_point(), Some(sibling_pt));
        assert!(ledger.outside(1));
        assert_eq!(ledger.destination_dispatch, None);

        ledger.clear();
        assert!(!ledger.is_thread_drag());
        assert_eq!(ledger.last_submitted_point(), None);
    }
}
