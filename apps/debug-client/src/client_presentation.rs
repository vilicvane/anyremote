//! Per-HWND receipts for launching a usable picture. A control reply, a
//! decoded sample, and a presented frame arrive independently.
use super::*;
use crate::WindowPresentation;
use anyremote_session::{Attachment, RetirementReason};
use viewport_state::FrameFloor;

struct Observer {
    session: u64,
    connection: u64,
    target: viewport_state::Target,
    notify: Rc<dyn Fn(EmbeddedEvent)>,
}

#[derive(Default)]
pub(super) struct Picture {
    observer: Option<Observer>,
    generation: u64,
    wire: Option<u64>,
    floor: Option<FrameFloor>,
    state: Option<WindowPresentation>,
    retired: bool,
}

impl Picture {
    pub fn new(session: u64, attachment: &Attachment, notify: Rc<dyn Fn(EmbeddedEvent)>) -> Self {
        Self {
            observer: attachment.target.window_id().map(|root| Observer {
                session,
                connection: attachment.connection_id,
                target: viewport_state::Target {
                    attachment: attachment.id,
                    root,
                },
                notify,
            }),
            ..Self::default()
        }
    }

    fn publish(&mut self, state: WindowPresentation) {
        if let Some(observer) = &self.observer {
            self.state = Some(state.clone());
            (observer.notify)(EmbeddedEvent::WindowPresentation {
                session_id: observer.session,
                connection_id: observer.connection,
                attachment: observer.target.attachment,
                window_id: observer.target.root,
                generation: self.generation,
                state,
            });
        }
    }

    fn begin(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("viewport generation exhausted");
        self.wire = None;
        self.floor = None;
        self.publish(WindowPresentation::Pending);
    }

    /// Invalidate a cached result before the native size event queues the
    /// viewport request, including when the viewer was previously parked.
    pub fn prepare(&mut self) {
        if !self.retired
            && self.observer.is_some()
            && (self.state != Some(WindowPresentation::Pending)
                || self.wire.is_some()
                || self.floor.is_some())
        {
            self.begin();
        }
    }

    pub fn sent(&mut self, wire: u64) {
        if self.retired || self.observer.is_none() {
            return;
        }
        if self.wire.is_some()
            || self.floor.is_some()
            || self.state != Some(WindowPresentation::Pending)
        {
            self.begin();
        }
        self.wire = Some(wire);
    }

    pub fn observe(&mut self, event: &ServerEvent) {
        let Some(observer) = &self.observer else {
            return;
        };
        if self.retired {
            return;
        }
        let target = observer.target;
        if let ServerEvent::AttachmentRetired {
            attachment, reason, ..
        } = event
            && *attachment == target.attachment
        {
            self.fail(match reason {
                RetirementReason::SourceClosed => "远端窗口已关闭。",
                RetirementReason::Failure(failure) => &failure.message,
            });
            self.retired = true;
            return;
        }
        if let ServerEvent::Fault {
            attachment: Some(attachment),
            error,
        } = event
            && *attachment == target.attachment
        {
            self.fail(&error.message);
            return;
        }
        if self.state != Some(WindowPresentation::Pending)
            || self.wire.is_none()
            || event.request_id().map(|id| id.get()) != self.wire
        {
            return;
        }
        self.wire = None;
        match event {
            ServerEvent::WindowViewport {
                attachment,
                min_mapping_id,
                ..
            } if *attachment == target.attachment => {
                self.floor = Some(FrameFloor {
                    target,
                    mapping: *min_mapping_id,
                });
            }
            ServerEvent::Error { error, .. } => self.fail(&error.message),
            _ => self.fail("远端返回了不匹配的窗口布局。"),
        }
    }

    pub fn fail(&mut self, reason: &str) {
        if self.observer.is_none() || matches!(self.state, Some(WindowPresentation::Failed(_))) {
            return;
        }
        if self.state != Some(WindowPresentation::Pending) {
            self.begin();
        }
        self.floor = None;
        self.publish(WindowPresentation::Failed(reason.to_owned()));
    }

    pub fn ready_generation(&self) -> Option<u64> {
        matches!(self.state, Some(WindowPresentation::Ready { .. })).then_some(self.generation)
    }

    pub fn awaiting_initial_viewport(&self) -> bool {
        self.state == Some(WindowPresentation::Pending)
            && self.wire.is_none()
            && self.floor.is_none()
    }

    pub fn unrestricted(&self) -> bool {
        self.state.is_none()
    }

    pub fn can_retry(&self) -> bool {
        !self.retired && matches!(self.state, Some(WindowPresentation::Failed(_)))
    }

    pub fn presented(&mut self, frame: &VideoHeader) -> bool {
        if self.state == Some(WindowPresentation::Pending)
            && self.floor.is_some_and(|floor| floor.admits(frame))
        {
            self.publish(WindowPresentation::Ready {
                mapping_id: frame.mapping_id,
            });
            return true;
        }
        false
    }

    /// Called only after the retained HWND's local size, DPI, source layout
    /// and existing presented header match its confirmed layout.
    pub fn reuse(&mut self, floor: FrameFloor, frame: &VideoHeader) -> bool {
        if !self.retired
            && self
                .observer
                .as_ref()
                .is_some_and(|o| o.target == floor.target)
            && !matches!(self.state, Some(WindowPresentation::Ready { .. }))
            && self.wire.is_none()
            && floor.admits(frame)
        {
            self.prepare();
            self.floor = Some(floor);
            return self.presented(frame);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::header;
    use anyremote_session::{
        CleanupResult, ErrorCode, Failure, RequestId, ViewTarget, WindowViewportMode,
    };

    type Receipts = Rc<RefCell<Vec<(u64, WindowPresentation)>>>;
    fn fixture() -> (Picture, Receipts) {
        let events = Receipts::default();
        let received = events.clone();
        let attachment = Attachment {
            connection_id: 2,
            id: 10,
            target: ViewTarget::Window {
                app_id: 3,
                window_id: 20,
            },
        };
        let picture = Picture::new(
            1,
            &attachment,
            Rc::new(move |event| {
                let EmbeddedEvent::WindowPresentation {
                    session_id,
                    connection_id,
                    attachment,
                    window_id,
                    generation,
                    state,
                } = event
                else {
                    panic!("unexpected receipt")
                };
                assert_eq!(
                    (session_id, connection_id, attachment, window_id),
                    (1, 2, 10, 20)
                );
                received.borrow_mut().push((generation, state));
            }),
        );
        (picture, events)
    }
    fn ack(wire: u64, floor: u64) -> ServerEvent {
        ServerEvent::WindowViewport {
            request_id: RequestId::new(wire).unwrap(),
            attachment: 10,
            size: [100, 100],
            window_dpi: 96,
            monitor_dpi: 96,
            mode: WindowViewportMode::Preserved,
            min_mapping_id: floor,
        }
    }
    fn error(wire: u64) -> ServerEvent {
        ServerEvent::Error {
            request_id: RequestId::new(wire).unwrap(),
            attachment: Some(10),
            error: Failure {
                code: ErrorCode::StaleGeometry,
                message: "source viewport changed".into(),
            },
        }
    }
    fn retired(attachment: u64) -> ServerEvent {
        ServerEvent::AttachmentRetired {
            attachment,
            reason: RetirementReason::SourceClosed,
            cleanup: CleanupResult::Complete,
        }
    }

    #[test]
    fn restored_background_frames_do_not_acknowledge_a_launch_or_repeat_a_viewport() {
        let (mut picture, events) = fixture();
        assert!(picture.unrestricted());
        assert!(!picture.presented(&header(12, 1)));
        assert!(events.borrow().is_empty());
        assert!(!picture.awaiting_initial_viewport());
        picture.prepare();
        assert!(!picture.unrestricted());
        assert!(picture.awaiting_initial_viewport());
        picture.sent(5);
        assert!(!picture.awaiting_initial_viewport());
        picture.observe(&ack(5, 12));
        assert!(!picture.awaiting_initial_viewport());
        assert!(!picture.presented(&header(11, 1)));
        assert!(picture.presented(&header(12, 1)));
        assert!(!picture.awaiting_initial_viewport());
        picture.prepare();
        picture.sent(6);
        picture.observe(&error(6));
        assert!(!picture.awaiting_initial_viewport());
    }

    #[test]
    fn a_confirmed_viewport_only_completes_on_its_own_presented_frame() {
        let (mut picture, events) = fixture();
        let mut other = header(12, 1);
        other.attachment = 11;
        let mut wrong_root = header(12, 1);
        let anyremote_session::media::ViewMapping::Window { window_id, .. } =
            &mut wrong_root.mapping
        else {
            unreachable!()
        };
        *window_id = 21;
        picture.prepare();
        picture.sent(5);
        picture.presented(&header(12, 1));
        picture.observe(&ack(5, 11));
        picture.observe(&error(5)); // duplicate after a valid control reply
        picture.presented(&other);
        picture.presented(&wrong_root);
        picture.presented(&header(10, 1));
        assert_eq!(*events.borrow(), [(1, WindowPresentation::Pending)]);
        picture.presented(&header(12, 1));
        picture.presented(&header(13, 1));
        assert_eq!(picture.ready_generation(), Some(1));
        assert_eq!(
            *events.borrow(),
            [
                (1, WindowPresentation::Pending),
                (1, WindowPresentation::Ready { mapping_id: 12 })
            ]
        );

        // A failed superseding request invalidates the old receipt; neither the
        // old success, a later picture nor retirement can erase the first error.
        picture.sent(6);
        assert_eq!(picture.ready_generation(), None);
        picture.sent(7);
        picture.observe(&error(6));
        picture.observe(&ack(6, 15));
        picture.observe(&error(7));
        picture.observe(&retired(10));
        picture.prepare();
        picture.sent(9);
        picture.observe(&ack(9, 1));
        picture.presented(&header(18, 1));
        assert_eq!(picture.ready_generation(), None);
        assert_eq!(
            &events.borrow()[2..],
            &[
                (2, WindowPresentation::Pending),
                (3, WindowPresentation::Pending),
                (
                    3,
                    WindowPresentation::Failed("source viewport changed".into())
                )
            ]
        );
    }

    #[test]
    fn layout_reuse_and_close_without_a_viewport_reply_are_scoped_to_the_attachment() {
        let (mut picture, events) = fixture();
        let floor = FrameFloor {
            target: viewport_state::Target {
                attachment: 10,
                root: 20,
            },
            mapping: 3,
        };
        picture.prepare();
        picture.sent(1);
        picture.prepare(); // parked and reselected with a different local size
        picture.observe(&ack(1, 3));
        picture.presented(&header(4, 1));
        picture.observe(&retired(11));
        assert_eq!(
            *events.borrow(),
            [
                (1, WindowPresentation::Pending),
                (2, WindowPresentation::Pending)
            ]
        );
        picture.reuse(floor, &header(2, 1));
        picture.reuse(floor, &header(4, 1)); // independently confirmed retained layout
        picture.reuse(floor, &header(4, 1));
        picture.observe(&retired(10));
        assert_eq!(
            &events.borrow()[2..],
            &[
                (2, WindowPresentation::Ready { mapping_id: 4 }),
                (3, WindowPresentation::Pending),
                (3, WindowPresentation::Failed("远端窗口已关闭。".into()))
            ]
        );
    }

    #[test]
    fn an_attachment_fault_before_first_frame_reports_the_reason_and_can_retry() {
        let (mut picture, events) = fixture();
        picture.prepare();
        picture.sent(4);
        let fault = |attachment| ServerEvent::Fault {
            attachment,
            error: Failure {
                code: ErrorCode::Platform,
                message: "native capture failed".into(),
            },
        };
        picture.observe(&fault(None));
        picture.observe(&fault(Some(11)));
        picture.observe(&fault(Some(10)));
        assert!(picture.can_retry());
        picture.observe(&ack(4, 1));
        picture.presented(&header(9, 1));
        picture.prepare();
        picture.sent(5);
        picture.observe(&ack(5, 6));
        picture.presented(&header(6, 1));
        assert_eq!(
            *events.borrow(),
            [
                (1, WindowPresentation::Pending),
                (
                    1,
                    WindowPresentation::Failed("native capture failed".into())
                ),
                (2, WindowPresentation::Pending),
                (2, WindowPresentation::Ready { mapping_id: 6 })
            ]
        );
        assert_eq!(picture.ready_generation(), Some(2));
    }
}
