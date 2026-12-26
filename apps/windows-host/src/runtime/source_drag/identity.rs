//! One immutable identity for an accepted pointer gesture.
//!
//! `hit` correlates the client's hit-test request. `down` is the request which
//! actually delivered the native left button. They are deliberately distinct:
//! protocol translation continues to report `hit`, while every later input,
//! landing, release and cleanup decision is bound to `down` and this scene.
use super::*;
use anyremote_windows_control::WindowId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct GestureIdentity {
    pub(super) connection: u64,
    pub(super) attachment: u64,
    pub(super) hit: RequestId,
    pub(super) down: RequestId,
    pub(super) root: WindowId,
    pub(super) app: u64,
    pub(super) mapping_floor: u64,
    pub(super) epoch: u64,
    pub(super) authority: u64,
    pub(super) desktop: u64,
    pub(super) scene: u64,
    pub(super) point: [i32; 2],
    pub(super) layout_generation: Option<u64>,
    pub(super) presented_landings: bool,
}

/// Proof that the native DOWN was written and its immutable identity was
/// revalidated immediately afterward. Promotion consumes this proof instead of
/// performing a second racy native read which could orphan the delivered
/// button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::runtime) struct DeliveredPress(GestureIdentity);

impl DeliveredPress {
    pub(super) fn identity(self) -> GestureIdentity {
        self.0
    }
}

/// One read of every mutable fact which can invalidate a delivered press.
/// Keeping the comparison pure makes each race independently testable without
/// manufacturing native input on a shared desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveGesture {
    connection: u64,
    attachment: u64,
    root: WindowId,
    app: Option<u64>,
    catalog_root: Option<WindowId>,
    catalog_app: Option<u64>,
    catalog_independent: bool,
    target_valid: bool,
    mapping_id: u64,
    epoch: u64,
    synchronized: bool,
    owns_left: bool,
    control: bool,
    authority_allowed: bool,
    authority: u64,
    desktop_ready: bool,
    desktop: u64,
    scene: u64,
    layout_generation: Option<u64>,
    viewport_busy: bool,
}

impl GestureIdentity {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        query: Query,
        down: RequestId,
        root: WindowId,
        app: u64,
        epoch: u64,
        authority: u64,
        desktop: u64,
        scene: u64,
        layout_generation: Option<u64>,
    ) -> Self {
        Self {
            connection: query.connection,
            attachment: query.attachment,
            hit: query.request,
            down,
            root,
            app,
            mapping_floor: query.mapping,
            epoch,
            authority,
            desktop,
            scene,
            point: query.point,
            layout_generation,
            presented_landings: query.presented_landings,
        }
    }

    pub(super) fn query(&self) -> Query {
        Query {
            connection: self.connection,
            request: self.hit,
            attachment: self.attachment,
            mapping: self.mapping_floor,
            window: self.root.value(),
            point: self.point,
            layout_generation: self.layout_generation,
            presented_landings: self.presented_landings,
            scene: self.scene,
        }
    }

    pub(super) fn connection(&self) -> u64 {
        self.connection
    }

    pub(super) fn attachment(&self) -> u64 {
        self.attachment
    }

    pub(super) fn hit(&self) -> RequestId {
        self.hit
    }

    pub(super) fn down(&self) -> RequestId {
        self.down
    }

    pub(super) fn root(&self) -> WindowId {
        self.root
    }

    pub(super) fn app(&self) -> u64 {
        self.app
    }

    pub(super) fn mapping_floor(&self) -> u64 {
        self.mapping_floor
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn point(&self) -> [i32; 2] {
        self.point
    }

    pub(super) fn layout_generation(&self) -> Option<u64> {
        self.layout_generation
    }

    pub(super) fn presented_landings(&self) -> bool {
        self.presented_landings
    }

    fn accepts(&self, live: LiveGesture) -> bool {
        live.connection == self.connection
            && live.attachment == self.attachment
            && live.root == self.root
            && live.app == Some(self.app)
            && live.catalog_root == Some(self.root)
            && live.catalog_app == Some(self.app)
            && live.catalog_independent
            && live.target_valid
            && live.mapping_id >= self.mapping_floor
            && live.synchronized
            && live.epoch == self.epoch
            && live.owns_left
            && live.control
            && live.authority_allowed
            && live.authority == self.authority
            && live.desktop_ready
            && live.desktop == self.desktop
            && live.scene == self.scene
            && self
                .layout_generation
                .is_none_or(|generation| live.layout_generation == Some(generation))
            && !live.viewport_busy
    }
}

impl Runtime {
    /// Build the identity immediately before the native DOWN write. No input
    /// has been delivered yet, so failure leaves no gesture behind.
    pub(in crate::runtime) fn gesture_candidate(
        &self,
        connection: u64,
        request: &InputRequest,
    ) -> Result<Option<GestureIdentity>> {
        let Some(hit) = request.observe_root_drag else {
            return Ok(None);
        };
        let (point, epoch, mapping_id) = match request.command {
            InputCommand::BeginClick {
                epoch,
                mapping_id,
                point,
                button: anyremote_session::Button::Left,
                ..
            }
            | InputCommand::Button {
                epoch,
                mapping_id,
                point,
                button: anyremote_session::Button::Left,
                down: true,
            } => (point, epoch, mapping_id),
            _ => return Ok(None),
        };
        let offer = self
            .hit_tests
            .drag
            .offered
            .as_ref()
            .filter(|offer| {
                let query = offer.query;
                query.connection == connection
                    && query.attachment == request.attachment
                    && query.request == hit
                    && query.mapping == mapping_id
                    && query.point == point
            })
            .context("root drag offer ended before the press")?;
        let active = self.active.as_ref().context("attachment retired")?;
        ensure!(
            active.identity.id == offer.query.attachment
                && active.identity.connection_id == offer.query.connection,
            "press attachment changed"
        );
        let view = active.view.window()?;
        let member = self
            .catalog
            .members
            .get(&offer.query.window)
            .context("pressed root left the authorized directory")?;
        ensure!(
            member.role == WindowRole::Independent
                && member.target.id() == view.target.id()
                && view.target.id().value() == offer.query.window
                && active.identity.target.app_id() == Some(member.app_id),
            "pressed root identity changed"
        );
        view.target.validate()?;
        Ok(Some(GestureIdentity::new(
            offer.query,
            request.id,
            view.target.id(),
            member.app_id,
            epoch,
            self.authority.info().revision,
            self.input_desktop.current().revision,
            self.input_scene_generation,
            offer.layout_generation,
        )))
    }

    /// A successful native write may still race a scene, authority, desktop or
    /// root replacement. Such a press is delivered, but it must never become an
    /// active gesture under the new scene.
    pub(in crate::runtime) fn gesture_identity_current(&self, identity: &GestureIdentity) -> bool {
        if let Some(retained) = self.retained_drag.as_ref().filter(|r| {
            r.connection_id == identity.connection && r.origin_attachment == identity.attachment
        }) {
            let keys = retained.input.keyboard_state();
            return retained.press_id == identity.down
                && retained.target.id() == identity.root
                && retained.target.process_alive()
                && keys.synchronized
                && keys.epoch == identity.epoch
                && retained.input.owns_button(anyremote_input::Button::Left)
                && self
                    .state
                    .require_gesture_control(identity.connection, identity.attachment)
                    .is_ok()
                && self.authority.allowed()
                && self.authority.info().revision == identity.authority
                && self.ordinary_desktop_ready()
                && self.input_desktop.current().revision == identity.desktop
                && self.input_scene_generation == identity.scene
                && !self.viewport.busy();
        }
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        let Ok(view) = active.view.window() else {
            return false;
        };
        let member = self.catalog.members.get(&identity.root.value());
        let keys = view.input.keyboard_state();
        identity.accepts(LiveGesture {
            connection: active.identity.connection_id,
            attachment: active.identity.id,
            root: view.target.id(),
            app: active.identity.target.app_id(),
            catalog_root: member.map(|member| member.target.id()),
            catalog_app: member.map(|member| member.app_id),
            catalog_independent: member
                .is_some_and(|member| member.role == WindowRole::Independent),
            target_valid: view.target.validate().is_ok(),
            mapping_id: view.stream.last_mapping_id(),
            epoch: keys.epoch,
            synchronized: keys.synchronized,
            owns_left: view.input.owns_button(anyremote_input::Button::Left),
            control: self
                .state
                .require_control(identity.connection, identity.attachment)
                .is_ok(),
            authority_allowed: self.authority.allowed(),
            authority: self.authority.info().revision,
            desktop_ready: self.ordinary_desktop_ready(),
            desktop: self.input_desktop.current().revision,
            scene: self.input_scene_generation,
            layout_generation: self
                .active_layout_generation(identity.connection, identity.attachment),
            viewport_busy: self.viewport.busy(),
        })
    }

    pub(in crate::runtime) fn validate_delivered_press(
        &self,
        identity: GestureIdentity,
    ) -> Option<DeliveredPress> {
        self.gesture_identity_current(&identity)
            .then_some(DeliveredPress(identity))
    }

    /// Advance the independent input scene. Media configuration revisions are
    /// not an input fence: only this generation invalidates hit offers, active
    /// presses, deferred input and released translation receipts.
    pub(in crate::runtime) fn advance_input_scene(&mut self, reason: &str) {
        self.input_scene_generation = self.input_scene_generation.wrapping_add(1);
        let Some(cleanup) = self.invalidate_scene_input(reason) else {
            return;
        };
        crate::diagnostic!(
            "{}",
            serde_json::json!({
                "event": "input_scene_invalidated",
                "reason": reason,
                "scene": self.input_scene_generation,
                "cleanup": cleanup,
            })
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::deferred;
    use super::*;
    use crate::runtime::cleanup::tests::broker_runtime;
    use std::sync::Mutex;
    use windows::core::w;

    static INPUT_CONTROLLER: Mutex<()> = Mutex::new(());

    struct Window(HWND);

    impl Window {
        fn new(title: &'static str) -> Self {
            // SAFETY: a hidden HWND owned by this fixture's private UI thread.
            Self(unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    windows::core::PCWSTR(
                        title
                            .encode_utf16()
                            .chain(Some(0))
                            .collect::<Vec<_>>()
                            .as_ptr(),
                    ),
                    WS_OVERLAPPEDWINDOW,
                    40,
                    40,
                    320,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            })
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: destroy only the HWND created by this fixture.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    struct Fixture {
        runtime: Runtime,
        connection: u64,
        attachment: u64,
        target: TrackedWindow,
        other: TrackedWindow,
        _windows: [Window; 2],
    }

    fn run(test: impl FnOnce()) {
        let _guard = INPUT_CONTROLLER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _apartment = native::Apartment::new().unwrap();
        let _dpi = native::PhysicalPixels::new().unwrap();
        test();
    }

    fn fixture() -> Fixture {
        let windows = [
            Window::new("gesture identity source"),
            Window::new("gesture identity other"),
        ];
        let (mut runtime, _peer, _events, _) = broker_runtime(false, false);
        runtime.input_broker.take();
        // Discard the cleanup fixture's simulated desktop lease. This fixture
        // owns only real hidden APP windows and sends no native input.
        runtime.state = SessionState::new(1).unwrap();
        let connection = runtime.state.connect("gesture identity".into()).unwrap();
        assert!(runtime.clients.contains_key(&connection));
        let target = runtime.tracker.track(windows[0].0).unwrap();
        let other = runtime.tracker.track(windows[1].0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        runtime
            .attach_window(connection, RequestId::new(10).unwrap(), target.id().value())
            .unwrap();
        let attachment = runtime.active.as_ref().unwrap().identity.id;
        runtime.state.claim_control(connection, attachment).unwrap();
        Fixture {
            runtime,
            connection,
            attachment,
            target,
            other,
            _windows: windows,
        }
    }

    fn offer(fixture: &Fixture, point: [i32; 2]) -> Offer {
        let query = Query {
            connection: fixture.connection,
            request: RequestId::new(30).unwrap(),
            attachment: fixture.attachment,
            mapping: 1,
            window: fixture.target.id().value(),
            point,
            layout_generation: Some(8),
            presented_landings: false,
            scene: fixture.runtime.input_scene_generation,
        };
        Offer {
            workspace: None,
            layout_generation: query.layout_generation,
            query,
            original: fixture.target.snapshot().unwrap(),
            anchor: [500, 400],
            caption_child: None,
        }
    }

    fn press(fixture: &Fixture, point: [i32; 2]) -> InputRequest {
        InputRequest {
            id: RequestId::new(33).unwrap(),
            attachment: fixture.attachment,
            gesture: None,
            observe_root_drag: Some(RequestId::new(30).unwrap()),
            observe_root_resize: false,
            command: InputCommand::BeginClick {
                sequence: 1,
                epoch: 7,
                mapping_id: 1,
                point,
                button: anyremote_session::Button::Left,
            },
        }
    }

    fn live(fixture: &Fixture, identity: GestureIdentity) -> LiveGesture {
        let member = fixture
            .runtime
            .catalog
            .members
            .get(&identity.root().value())
            .unwrap();
        LiveGesture {
            connection: fixture.connection,
            attachment: fixture.attachment,
            root: fixture.target.id(),
            app: Some(member.app_id),
            catalog_root: Some(member.target.id()),
            catalog_app: Some(member.app_id),
            catalog_independent: true,
            target_valid: true,
            mapping_id: identity.mapping_floor(),
            epoch: identity.epoch(),
            synchronized: true,
            owns_left: true,
            control: true,
            authority_allowed: true,
            authority: identity.authority,
            desktop_ready: true,
            desktop: identity.desktop,
            scene: identity.scene,
            layout_generation: identity.layout_generation(),
            viewport_busy: false,
        }
    }

    #[test]
    fn candidate_keeps_hit_and_actual_down_distinct() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));

            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();

            assert_eq!(identity.hit(), RequestId::new(30).unwrap());
            assert_eq!(identity.down(), request.id);
            assert_ne!(identity.hit(), identity.down());
            assert_eq!(identity.query(), offer(&fixture, [10, 20]).query);
        });
    }

    #[test]
    fn live_gesture_requires_every_mutable_binding() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let baseline = live(&fixture, identity);
            assert!(identity.accepts(baseline));

            let mut changed = baseline;
            changed.connection += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.attachment += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.root = fixture.other.id();
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.app = None;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.catalog_root = Some(fixture.other.id());
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.catalog_app = None;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.catalog_independent = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.target_valid = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.mapping_id = identity.mapping_floor() - 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.epoch += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.synchronized = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.owns_left = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.control = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.authority_allowed = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.authority += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.desktop_ready = false;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.desktop += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.scene += 1;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.layout_generation = None;
            assert!(!identity.accepts(changed));
            changed = baseline;
            changed.viewport_busy = true;
            assert!(!identity.accepts(changed));
        });
    }

    #[test]
    fn failed_down_delivery_never_promotes_a_press() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let active = fixture.runtime.active.as_mut().unwrap();
            let result = active.begin_click(1, 7, 1, [10, 20], anyremote_input::Button::Left);
            assert!(result.is_err());
            assert!(!active.view.owns_button(anyremote_input::Button::Left));

            fixture
                .runtime
                .record_drag_input(fixture.connection, &request, false, None)
                .expect("failed delivery has no promotion proof");

            assert!(fixture.runtime.hit_tests.drag.active.is_none());
        });
    }

    #[test]
    fn postwrite_proof_is_not_read_again_before_promotion() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            let mut offered = offer(&fixture, [10, 20]);
            offered.original.foreground = true;
            fixture.runtime.hit_tests.drag.offered = Some(offered);
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            // The caller already validated this identity immediately after
            // its native write. A later native read can legitimately differ;
            // it must not turn the delivered button into an ownerless press.
            assert!(!fixture.runtime.gesture_identity_current(&identity));

            fixture
                .runtime
                .record_drag_input(
                    fixture.connection,
                    &request,
                    true,
                    Some(DeliveredPress(identity)),
                )
                .expect("postwrite proof promotes without a second native read");

            assert_eq!(
                fixture
                    .runtime
                    .hit_tests
                    .drag
                    .active
                    .as_ref()
                    .map(|press| press.identity),
                Some(identity)
            );
        });
    }

    #[test]
    fn delivered_press_without_its_offer_is_explicitly_returned() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            fixture.runtime.hit_tests.drag.offered = None;

            let failure = fixture
                .runtime
                .record_drag_input(
                    fixture.connection,
                    &request,
                    true,
                    Some(DeliveredPress(identity)),
                )
                .expect_err("a delivered press cannot be promoted without its offer");

            assert!(
                failure
                    .error
                    .to_string()
                    .contains("lost its root drag offer")
            );
            assert!(fixture.runtime.hit_tests.drag.active.is_none());
            assert!(fixture.runtime.hit_tests.drag.offered.is_none());
        });
    }

    #[test]
    fn delivered_background_press_without_a_foreground_proof_is_returned() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            let mut offered = offer(&fixture, [10, 20]);
            offered.original.foreground = false;
            fixture.runtime.hit_tests.drag.offered = Some(offered);
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();

            let failure = fixture
                .runtime
                .record_drag_input(
                    fixture.connection,
                    &request,
                    true,
                    Some(DeliveredPress(identity)),
                )
                .expect_err("a background press needs its established foreground root");

            assert!(
                failure
                    .error
                    .to_string()
                    .contains("did not establish the offered source root")
            );
            assert!(fixture.runtime.hit_tests.drag.active.is_none());
        });
    }

    #[test]
    fn scene_advance_invalidates_offer_active_and_released_gesture_state() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            let offered = offer(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offered);
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let original = fixture.target.snapshot().unwrap();
            fixture.runtime.hit_tests.drag.active = Some(Press {
                identity,
                layout: None,
                original: original.clone(),
                anchor: [500, 400],
                coord_ref_delta: [0, 0],
                coord_ref_remote: [500, 400],
                follow_root: false,
                follow_maximized_caption: false,
                observe_resize: false,
                caption_origin: false,
                motion: Motion::Undecided,
                delivery: DeliveryLedger::default(),
            });
            fixture.runtime.hit_tests.drag.released = Some(Released {
                identity,
                up: RequestId::new(40).unwrap(),
                motion: Motion::Undecided,
                measured: original,
                terminal: None,
                measured_delivered: false,
                at: Instant::now(),
            });
            let before = fixture.runtime.input_scene_generation;

            fixture.runtime.advance_input_scene("test scene change");

            assert_eq!(fixture.runtime.input_scene_generation, before + 1);
            assert!(fixture.runtime.hit_tests.drag.offered.is_none());
            assert!(fixture.runtime.hit_tests.drag.active.is_none());
            assert!(fixture.runtime.hit_tests.drag.released.is_none());
            assert!(fixture.runtime.hit_tests.drag.pending.is_none());
        });
    }

    #[test]
    fn view_release_invalidates_offer_active_released_and_pending_gesture_state() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let original = fixture.target.snapshot().unwrap();
            fixture.runtime.hit_tests.drag.active = Some(Press {
                identity,
                layout: None,
                original: original.clone(),
                anchor: [500, 400],
                coord_ref_delta: [0, 0],
                coord_ref_remote: [500, 400],
                follow_root: false,
                follow_maximized_caption: false,
                observe_resize: false,
                caption_origin: false,
                motion: Motion::Undecided,
                delivery: DeliveryLedger::default(),
            });
            fixture.runtime.hit_tests.drag.released = Some(Released {
                identity,
                up: RequestId::new(40).unwrap(),
                motion: Motion::Undecided,
                measured: original,
                terminal: None,
                measured_delivered: false,
                at: Instant::now(),
            });
            let scope = deferred::Scope::test(
                identity,
                anyremote_session::InputSnapshot {
                    keyboard: anyremote_session::KeyboardState {
                        epoch: identity.epoch(),
                        synchronized: true,
                        pressed: Vec::new(),
                    },
                    buttons: vec![anyremote_session::Button::Left],
                },
            );
            fixture.runtime.hit_tests.drag.pending = Some(deferred::Pending::test_new(
                scope,
                InputRequest {
                    id: RequestId::new(41).unwrap(),
                    attachment: fixture.attachment,
                    gesture: None,
                    observe_root_drag: Some(identity.hit()),
                    observe_root_resize: false,
                    command: InputCommand::PointerMove {
                        epoch: identity.epoch(),
                        mapping_id: identity.mapping_floor(),
                        point: [12, 22],
                    },
                },
                fixture.runtime.observation_generation,
                Instant::now(),
            ));

            fixture.runtime.release_view();

            assert!(fixture.runtime.hit_tests.drag.offered.is_none());
            assert!(fixture.runtime.hit_tests.drag.active.is_none());
            assert!(fixture.runtime.hit_tests.drag.released.is_none());
            assert!(fixture.runtime.hit_tests.drag.pending.is_none());
        });
    }

    #[test]
    fn retained_drag_identity_and_release_survive_closed_origin_without_catalog_membership() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let original = fixture.target.snapshot().unwrap();
            let orig_id = fixture.target.id().value();

            // Simulate the origin attachment detaching into RetainedDrag after
            // its HWND closed while holding the active session control lease.
            fixture
                .runtime
                .state
                .detach_retaining_gesture(fixture.connection, fixture.attachment)
                .unwrap();
            let active = fixture.runtime.active.take().unwrap();
            let ViewResources::Window(window) = active.view else {
                unreachable!()
            };
            let crate::attachment::WindowView {
                target,
                input,
                stream,
                ..
            } = *window;
            drop(stream);
            fixture.runtime.media_routes.retire(fixture.attachment);
            fixture.runtime.catalog.members.remove(&orig_id);
            fixture.runtime.retained_drag = Some(crate::attachment::RetainedDrag {
                connection_id: fixture.connection,
                origin_attachment: fixture.attachment,
                press_id: identity.down(),
                target,
                input,
                pending_thread_drag: None,
                deadline: Instant::now() + Duration::from_secs(30),
            });
            fixture.runtime.hit_tests.drag.active = Some(Press {
                identity,
                layout: None,
                original,
                anchor: [500, 400],
                coord_ref_delta: [0, 0],
                coord_ref_remote: [500, 400],
                follow_root: false,
                follow_maximized_caption: false,
                observe_resize: false,
                caption_origin: false,
                motion: Motion::Undecided,
                delivery: DeliveryLedger::default(),
            });

            // Before left button ownership is established on the synthetic
            // controller, gesture_identity_current must stay false (fail closed).
            assert!(!fixture.runtime.gesture_identity_current(&identity));
            // Releasing the retained drag frees the session lease cleanly.
            let cleanup = fixture.runtime.release_retained_drag();
            assert_eq!(cleanup, CleanupResult::Complete);
            assert!(fixture.runtime.retained_drag.is_none());
            assert!(fixture.runtime.hit_tests.drag.active.is_none());
            assert_eq!(
                fixture.runtime.state.snapshot().lease,
                LeaseState::Available
            );
        });
    }

    #[test]
    fn retire_viewport_for_retained_drag_preserves_scene_press_pending_and_clears_vp_busy() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let original = fixture.target.snapshot().unwrap();
            let scene_before = fixture.runtime.input_scene_generation;

            // Install an active press, a deferred held move, and a pending
            // viewport request (reproducing the exact live f355c0f crash state
            // where `retire_viewport` previously ran `advance_input_scene` and
            // wedged `viewport.busy() == true` forever).
            fixture.runtime.hit_tests.drag.active = Some(Press {
                identity,
                layout: None,
                original,
                anchor: [500, 400],
                coord_ref_delta: [0, 0],
                coord_ref_remote: [500, 400],
                follow_root: false,
                follow_maximized_caption: false,
                observe_resize: false,
                caption_origin: false,
                motion: Motion::Undecided,
                delivery: DeliveryLedger::default(),
            });
            fixture.runtime.hit_tests.drag.pending = Some(deferred::Pending::test_new(
                deferred::Scope::test(
                    identity,
                    anyremote_session::InputSnapshot {
                        keyboard: anyremote_session::KeyboardState {
                            epoch: identity.epoch(),
                            synchronized: true,
                            pressed: Vec::new(),
                        },
                        buttons: vec![anyremote_session::Button::Left],
                    },
                ),
                InputRequest {
                    id: RequestId::new(40).unwrap(),
                    attachment: fixture.attachment,
                    gesture: None,
                    observe_root_drag: Some(identity.hit()),
                    observe_root_resize: false,
                    command: InputCommand::PointerMove {
                        epoch: identity.epoch(),
                        mapping_id: identity.mapping_floor(),
                        point: [18, 22],
                    },
                },
                fixture.runtime.observation_generation,
                Instant::now(),
            ));
            fixture
                .runtime
                .viewport
                .await_test_frame(fixture.connection, fixture.attachment);
            assert!(fixture.runtime.viewport.busy());

            fixture
                .runtime
                .retire_viewport_for_retained_drag(fixture.connection, fixture.attachment);

            assert_eq!(fixture.runtime.input_scene_generation, scene_before);
            assert!(fixture.runtime.hit_tests.drag.active.is_some());
            assert!(fixture.runtime.hit_tests.drag.pending.is_some());
            assert!(!fixture.runtime.viewport.busy());
            assert_eq!(
                fixture.runtime.state.snapshot().lease,
                LeaseState::Held {
                    attachment: fixture.attachment
                }
            );
        });
    }

    #[test]
    fn retained_drag_release_waits_for_pending_text_cleanup_without_reporting_input_failure() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();

            fixture
                .runtime
                .state
                .detach_retaining_gesture(fixture.connection, fixture.attachment)
                .unwrap();
            let active = fixture.runtime.active.take().unwrap();
            let ViewResources::Window(window) = active.view else {
                unreachable!()
            };
            let crate::attachment::WindowView {
                target,
                input,
                stream,
                ..
            } = *window;
            drop(stream);
            fixture.runtime.media_routes.retire(fixture.attachment);
            fixture.runtime.retained_drag = Some(crate::attachment::RetainedDrag {
                connection_id: fixture.connection,
                origin_attachment: fixture.attachment,
                press_id: identity.down(),
                target,
                input,
                pending_thread_drag: None,
                deadline: Instant::now() + Duration::from_secs(30),
            });

            // Simulate asynchronous TSF text cleanup still pending when UP arrives.
            let pending_text = CleanupResult::Pending {
                error: Runtime::failure(
                    ErrorCode::TextCleanupInProgress,
                    "remote text lease has not confirmed cleanup",
                ),
            };
            fixture
                .runtime
                .text
                .set_cleanup_observation_for_test(fixture.attachment, pending_text.clone());

            let (native, cleanup) = fixture.runtime.finish_retained_drag_after_up();
            assert!(
                native.is_ok(),
                "native input cleanup succeeded; accepted UP must not fail"
            );
            assert_eq!(cleanup, pending_text);
            assert!(fixture.runtime.retained_drag.is_none());
            assert!(!fixture.runtime.viewport.busy());
            assert_eq!(
                fixture.runtime.state.snapshot().lease,
                LeaseState::Releasing {
                    attachment: fixture.attachment
                }
            );

            // Once TSF confirms cleanup, poll_cleanup transitions lease to Available.
            fixture
                .runtime
                .text
                .set_cleanup_observation_for_test(fixture.attachment, CleanupResult::Complete);
            assert_eq!(fixture.runtime.poll_cleanup(true), CleanupResult::Complete);
            assert_eq!(
                fixture.runtime.state.snapshot().lease,
                LeaseState::Available
            );
            assert!(!fixture.runtime.viewport.busy());
        });
    }

    #[test]
    fn owned_key_ups_and_drag_modifiers_preserve_active_drag_press() {
        run(|| {
            let mut fixture = fixture();
            let request = press(&fixture, [10, 20]);
            fixture.runtime.hit_tests.drag.offered = Some(offer(&fixture, [10, 20]));
            let identity = fixture
                .runtime
                .gesture_candidate(fixture.connection, &request)
                .unwrap()
                .unwrap();
            let original = fixture.target.snapshot().unwrap();
            fixture.runtime.hit_tests.drag.active = Some(Press {
                identity,
                layout: None,
                original,
                anchor: [500, 400],
                coord_ref_delta: [0, 0],
                coord_ref_remote: [500, 400],
                follow_root: false,
                follow_maximized_caption: false,
                observe_resize: false,
                caption_origin: false,
                motion: Motion::Undecided,
                delivery: DeliveryLedger::default(),
            });

            // Releasing an already-owned key during drag must not clear Press.
            let key_up = InputRequest {
                id: RequestId::new(41).unwrap(),
                attachment: fixture.attachment,
                gesture: None,
                observe_root_drag: None,
                observe_root_resize: false,
                command: InputCommand::Keyboard {
                    sequence: 2,
                    events: vec![anyremote_session::KeyboardEvent::KeyEvent {
                        epoch: identity.epoch(),
                        key: anyremote_session::KeyIdentity {
                            virtual_key: 0x41,
                            scan_code: 0x1e,
                            extended: false,
                        },
                        down: false,
                        repeat: false,
                        repeat_count: 1,
                        system: false,
                    }],
                },
            };
            assert!(owned_key_ups(&key_up.command, identity.epoch()));
            fixture
                .runtime
                .record_drag_input(fixture.connection, &key_up, true, None)
                .unwrap();
            assert!(fixture.runtime.hit_tests.drag.active.is_some());
        });
    }
}
