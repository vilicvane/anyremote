//! Per-HWND receipts for launching a usable picture. A control reply, a
//! decoded sample, and a presented frame arrive independently.
use super::*;
use crate::WindowPresentation;
use anyremote_session::{Attachment, DisplayInfo, RetirementReason, ViewTarget};
use viewport_state::FrameFloor;

struct Observer {
    session: u64,
    attachment: Attachment,
    notify: Rc<dyn Fn(EmbeddedEvent)>,
}

#[derive(Default)]
pub(super) struct Picture {
    observer: Option<Observer>,
    generation: u64,
    last_ready_generation: Option<u64>,
    display_revision: Option<u64>,
    wire: Option<u64>,
    floor: Option<FrameFloor>,
    state: Option<WindowPresentation>,
    retired: bool,
}

impl Picture {
    pub fn new(session: u64, attachment: &Attachment, notify: Rc<dyn Fn(EmbeddedEvent)>) -> Self {
        Self {
            observer: Some(Observer {
                session,
                attachment: attachment.clone(),
                notify,
            }),
            ..Self::default()
        }
    }

    fn publish(&mut self, state: WindowPresentation) {
        if let Some(observer) = &self.observer {
            self.state = Some(state.clone());
            let attachment = &observer.attachment;
            (observer.notify)(match attachment.target {
                ViewTarget::Window { window_id, .. } => EmbeddedEvent::WindowPresentation {
                    session_id: observer.session,
                    connection_id: attachment.connection_id,
                    attachment: attachment.id,
                    window_id,
                    generation: self.generation,
                    state,
                },
                ViewTarget::Desktop { display_id } => EmbeddedEvent::DisplayPresentation {
                    session_id: observer.session,
                    connection_id: attachment.connection_id,
                    attachment: attachment.id,
                    display_id,
                    revision: self.display_revision.expect("display geometry is bound"),
                    generation: self.generation,
                    state,
                },
            });
        }
    }

    fn window(&self) -> Option<viewport_state::Target> {
        let attachment = &self.observer.as_ref()?.attachment;
        Some(viewport_state::Target {
            attachment: attachment.id,
            root: attachment.target.window_id()?,
        })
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
            && self.window().is_some()
            && (self.state != Some(WindowPresentation::Pending)
                || self.wire.is_some()
                || self.floor.is_some())
        {
            self.begin();
        }
    }

    pub fn sent(&mut self, wire: u64) {
        if self.retired || self.window().is_none() {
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
        let id = observer.attachment.id;
        if let ServerEvent::AttachmentRetired {
            attachment, reason, ..
        } = event
            && *attachment == id
        {
            self.fail(match reason {
                RetirementReason::SourceClosed if self.window().is_some() => "远端窗口已关闭。",
                RetirementReason::SourceClosed => "远端显示器已断开。",
                RetirementReason::Failure(failure) => &failure.message,
            });
            self.retired = true;
            return;
        }
        if let ServerEvent::Fault {
            attachment: Some(attachment),
            error,
        } = event
            && *attachment == id
        {
            self.fail(&error.message);
            return;
        }
        let Some(target) = self.window() else {
            return;
        };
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
        if self.window().is_none() && self.display_revision.is_none() {
            // No monitor revision has been bound yet. The attach reply or
            // directory removal reports a failure that predates this binding.
            return;
        }
        if self.state != Some(WindowPresentation::Pending) {
            self.begin();
        }
        self.floor = None;
        self.last_ready_generation = None;
        self.publish(WindowPresentation::Failed(reason.to_owned()));
    }

    pub fn ready_generation(&self) -> Option<u64> {
        matches!(self.state, Some(WindowPresentation::Ready { .. })).then_some(self.generation)
    }

    /// Whether a mapped window that already presented `generation` remains healthy
    /// enough to receive launcher foreground focus even while a follow-up viewport
    /// negotiation (e.g. an external window manager resize or maximize reflection)
    /// is pending or has since completed.
    pub fn focusable_window_generation(&self, generation: u64) -> bool {
        !self.retired
            && self.window().is_some()
            && !matches!(self.state, Some(WindowPresentation::Failed(_)))
            && self
                .last_ready_generation
                .is_some_and(|ready| ready >= generation)
    }

    /// Reconcile the image already presented in this HWND with the monitor
    /// catalog. The capture and topology notifications can arrive in either order.
    pub fn display(
        &mut self,
        display: &DisplayInfo,
        header: Option<&VideoHeader>,
        newly_presented: bool,
    ) -> bool {
        let Some(observer) = &self.observer else {
            return false;
        };
        if self.retired
            || observer.attachment.target
                != (ViewTarget::Desktop {
                    display_id: display.display_id,
                })
        {
            return false;
        }
        let mapping = crate::embedded::desktop_picture(
            &observer.attachment,
            header,
            std::slice::from_ref(display),
        )
        .and_then(|_| header.map(|h| h.mapping_id));
        if self.display_revision != Some(display.revision)
            || (mapping.is_none() && self.ready_generation().is_some())
            || (mapping.is_some() && newly_presented && self.can_retry())
        {
            self.display_revision = Some(display.revision);
            self.last_ready_generation = None;
            self.begin();
        }
        if let Some(mapping_id) = mapping
            && self.state == Some(WindowPresentation::Pending)
        {
            self.last_ready_generation = Some(self.generation);
            self.publish(WindowPresentation::Ready { mapping_id });
            return true;
        }
        false
    }

    pub fn ready_display(&self, current: Option<(u64, u64)>) -> bool {
        self.display_revision
            .zip(self.observer.as_ref())
            .is_some_and(|(revision, o)| {
                self.ready_generation().is_some() && current == Some((o.attachment.id, revision))
            })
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
            self.last_ready_generation = Some(self.generation);
            self.publish(WindowPresentation::Ready {
                mapping_id: frame.mapping_id,
            });
            return true;
        }
        false
    }

    /// Marks a remote-driven overlay or transient popup as ready as soon as its
    /// first matching frame presents, without a `SetWindowViewport` round-trip.
    pub fn present_remote_driven(&mut self, frame: &VideoHeader) -> bool {
        let Some(target) = self.window() else {
            return false;
        };
        if self.retired
            || frame.attachment != target.attachment
            || !frame
                .mapping
                .window()
                .is_some_and(|(root, _, _)| root == target.root)
            || matches!(self.state, Some(WindowPresentation::Ready { .. }))
        {
            return false;
        }
        self.generation = self
            .generation
            .checked_add(1)
            .expect("viewport generation exhausted");
        self.last_ready_generation = Some(self.generation);
        self.publish(WindowPresentation::Ready {
            mapping_id: frame.mapping_id,
        });
        true
    }

    /// Marks a background-opened or restored parked window as visibly
    /// presented on the local desktop/taskbar without requiring an active
    /// `SetWindowViewport` round-trip. Keeps `prepare()` ready to negotiate a
    /// fresh viewport generation when the user later activates the window.
    pub fn present_background(&mut self, mapping_id: u64) {
        if self.retired || self.window().is_none() || self.state.is_some() {
            return;
        }
        self.generation = self
            .generation
            .checked_add(1)
            .expect("viewport generation exhausted");
        self.last_ready_generation = Some(self.generation);
        self.publish(WindowPresentation::Ready { mapping_id });
    }

    /// Called only after the retained HWND's local size, DPI, source layout
    /// and existing presented header match its confirmed layout.
    pub fn reuse(&mut self, floor: FrameFloor, frame: &VideoHeader) -> bool {
        if !self.retired
            && self.window() == Some(floor.target)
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
            workspace_origin: [0, 0],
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
            retained_press: None,
        }
    }

    #[test]
    fn desktop_receipts_follow_the_presented_monitor_geometry_in_either_arrival_order() {
        let display = DisplayInfo {
            display_id: 20,
            name: "Secondary".into(),
            revision: 4,
            bounds: [-100, 0, 0, 100],
            dpi: 144,
            primary: false,
        };
        let attachment = Attachment {
            id: 10,
            connection_id: 2,
            target: ViewTarget::Desktop { display_id: 20 },
        };
        let events = Rc::new(RefCell::new(Vec::new()));
        let observed = events.clone();
        let mut picture = Picture::new(
            7,
            &attachment,
            Rc::new(move |e| {
                let EmbeddedEvent::DisplayPresentation {
                    session_id,
                    connection_id,
                    attachment,
                    display_id,
                    revision,
                    generation,
                    state,
                } = e
                else {
                    panic!("unexpected APP event")
                };
                assert_eq!(
                    (session_id, connection_id, attachment, display_id),
                    (7, 2, 10, 20)
                );
                observed.borrow_mut().push((revision, generation, state));
            }),
        );
        let image = |d: &DisplayInfo| {
            let mut h = header(31, 1);
            h.mapping = anyremote_session::media::ViewMapping::Desktop {
                display_id: d.display_id,
                revision: d.revision,
                bounds: d.bounds,
                dpi: d.dpi,
            };
            h
        };
        let first = image(&display);
        assert!(!picture.display(&display, None, false));
        for bad in [
            VideoHeader {
                attachment: 99,
                ..first.clone()
            },
            image(&DisplayInfo {
                display_id: 99,
                ..display.clone()
            }),
            image(&DisplayInfo {
                bounds: [0, 0, 100, 100],
                ..display.clone()
            }),
            image(&DisplayInfo {
                dpi: 96,
                ..display.clone()
            }),
            header(31, 1),
        ] {
            assert!(!picture.display(&display, Some(&bad), true));
        }
        assert!(picture.display(&display, Some(&first), true));
        assert!(picture.ready_display(Some((10, 4))));
        assert!(!picture.ready_display(Some((99, 4))));
        assert!(!picture.ready_display(Some((10, 5))));
        let next = DisplayInfo {
            revision: 5,
            ..display.clone()
        };
        let newer = image(&next);
        // The HWND now shows a new geometry, but the catalog still describes the old one.
        assert!(!picture.display(&display, Some(&newer), true));
        assert_eq!(picture.ready_generation(), None);
        assert!(picture.display(&next, Some(&newer), false));
        // A late old frame invalidates the receipt even for the same catalog revision.
        assert!(!picture.display(&next, Some(&first), true));
        assert!(picture.display(&next, Some(&newer), true));
        assert!(!picture.display(&next, Some(&newer), true));
        assert_eq!(picture.ready_generation(), Some(4));
        picture.observe(&retired(99));
        picture.observe(&retired(10));
        assert!(!picture.display(&next, Some(&newer), true));
        assert_eq!(picture.ready_generation(), None);
        use WindowPresentation::{Failed, Pending, Ready};
        assert_eq!(
            *events.borrow(),
            [
                (4, 1, Pending),
                (4, 1, Ready { mapping_id: 31 }),
                (4, 2, Pending),
                (5, 3, Pending),
                (5, 3, Ready { mapping_id: 31 }),
                (5, 4, Pending),
                (5, 4, Ready { mapping_id: 31 }),
                (5, 5, Pending),
                (5, 5, Failed("远端显示器已断开。".into())),
            ]
        );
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
        assert!(picture.focusable_window_generation(2));
        assert!(!picture.focusable_window_generation(3));
    }

    #[test]
    fn post_ready_window_renegotiation_remains_focusable_until_failed_or_retired() {
        let (mut picture, _) = fixture();
        picture.prepare();
        picture.sent(1);
        picture.observe(&ack(1, 5));
        assert!(!picture.focusable_window_generation(1));

        assert!(picture.presented(&header(5, 1)));
        assert!(picture.focusable_window_generation(1));

        // An external WM resize or maximize transition starts a newer viewport
        // generation while the HWND still shows a real picture.
        picture.sent(2);
        assert_eq!(picture.ready_generation(), None);
        assert!(picture.focusable_window_generation(1));
        assert!(!picture.focusable_window_generation(2));

        picture.observe(&ack(2, 9));
        assert!(picture.presented(&header(9, 1)));
        assert!(picture.focusable_window_generation(1));
        assert!(picture.focusable_window_generation(2));

        // Failure revokes prior receipts even if a later retry becomes pending.
        picture.sent(3);
        picture.observe(&error(3));
        assert!(!picture.focusable_window_generation(1));
        assert!(!picture.focusable_window_generation(2));

        picture.prepare();
        picture.sent(4);
        assert!(!picture.focusable_window_generation(1));
        assert!(!picture.focusable_window_generation(2));

        picture.observe(&ack(4, 12));
        assert!(picture.presented(&header(12, 1)));
        assert!(picture.focusable_window_generation(4));

        picture.observe(&retired(10));
        assert!(!picture.focusable_window_generation(4));
    }

    #[test]
    fn background_presented_parked_window_publishes_ready_and_supports_later_activation() {
        let (mut picture, events) = fixture();
        assert!(picture.unrestricted());

        picture.present_background(7);
        assert!(!picture.unrestricted());
        assert_eq!(picture.ready_generation(), Some(1));
        assert!(picture.focusable_window_generation(1));

        // Duplicate background presentation notifications are idempotent.
        picture.present_background(8);
        assert_eq!(picture.ready_generation(), Some(1));

        // Later selection negotiates a fresh viewport generation cleanly.
        picture.prepare();
        picture.sent(1);
        picture.observe(&ack(1, 12));
        assert!(picture.focusable_window_generation(1));
        assert!(picture.presented(&header(12, 1)));
        assert_eq!(picture.ready_generation(), Some(2));
        assert_eq!(
            *events.borrow(),
            [
                (1, WindowPresentation::Ready { mapping_id: 7 }),
                (2, WindowPresentation::Pending),
                (2, WindowPresentation::Ready { mapping_id: 12 }),
            ]
        );
    }

    #[test]
    fn remote_driven_picture_becomes_ready_on_first_matching_frame_without_viewport_negotiation() {
        let (mut picture, events) = fixture();
        assert!(picture.unrestricted());

        let mut wrong_attachment = header(5, 1);
        wrong_attachment.attachment = 99;
        assert!(!picture.present_remote_driven(&wrong_attachment));

        let mut wrong_root = header(5, 1);
        let anyremote_session::media::ViewMapping::Window { window_id, .. } =
            &mut wrong_root.mapping
        else {
            unreachable!()
        };
        *window_id = 999;
        assert!(!picture.present_remote_driven(&wrong_root));
        assert!(events.borrow().is_empty());

        // First matching frame publishes Ready immediately with no SetWindowViewport wire/floor.
        assert!(picture.present_remote_driven(&header(5, 1)));
        assert_eq!(picture.ready_generation(), Some(1));
        assert!(picture.focusable_window_generation(1));

        // Subsequent matching frames are idempotent.
        assert!(!picture.present_remote_driven(&header(6, 1)));
        assert_eq!(picture.ready_generation(), Some(1));

        // Retirement prevents any later Ready publication.
        picture.observe(&retired(10));
        assert!(!picture.present_remote_driven(&header(7, 1)));
        assert_eq!(
            *events.borrow(),
            [
                (1, WindowPresentation::Ready { mapping_id: 5 }),
                (2, WindowPresentation::Pending),
                (2, WindowPresentation::Failed("远端窗口已关闭。".into())),
            ]
        );
    }
}
