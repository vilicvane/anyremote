//! Production motion/last-frame predicates with real, distinct strong HWND
//! identities. Geometry/state transformations below are explicit model input;
//! no native resize, foreground, input, video capture or desktop switch occurs.
use super::*;
use crate::runtime::cleanup::tests::native_test_desktop;
use anyremote_windows_control::{Error as ControlError, Rect, WindowTracker};
use windows::core::w;

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: own visible HWND on a newly created non-input desktop only.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("own resize model fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                640,
                480,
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
        // SAFETY: exact own HWND destroyed on its original private UI thread.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn snapshot(target: &TrackedWindow) -> WindowSnapshot {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match target.snapshot() {
            Ok(sample) => return sample,
            // Only a proven event during the native read permits resampling.
            Err(ControlError::StateChanged) if Instant::now() < deadline => thread::yield_now(),
            Err(error) => panic!("private snapshot: {error}"),
        }
    }
}

fn run(test: impl FnOnce() + Send + 'static) {
    native_test_desktop::run(move || {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: opt out only this fresh private UI thread before its first
        // top-level WM_CREATE. These model tests have no text/input. Implicit
        // IME helper threads can otherwise retain the desktop after UI exit.
        assert!(unsafe {
            ImmDisableIME(windows::Win32::System::Threading::GetCurrentThreadId()).as_bool()
        });
        test();
    });
}

fn samples(test: impl FnOnce(WindowSnapshot, WindowSnapshot) + Send + 'static) {
    run(move || {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let first = Window::new();
        let second = Window::new();
        let tracker = WindowTracker::new().unwrap();
        let a = tracker.track(first.0).unwrap();
        let b = tracker.track(second.0).unwrap();
        let mut first = snapshot(&a);
        let mut second = snapshot(&b);
        assert_ne!(first.id, second.id);
        assert!(first.visible && first.enabled && !first.minimized && !first.maximized);
        assert!(first.client.width() > 100 && first.client.height() > 100);
        // Private non-input HWNDs cannot establish global foreground. The model
        // tests supply that prerequisite, never invoke an activation API.
        assert!(!first.foreground && !second.foreground);
        first.foreground = true;
        second.foreground = true;
        test(first, second);
    });
}

fn shifted(rect: Rect, delta: [i32; 4]) -> Rect {
    Rect {
        left: rect.left + delta[0],
        top: rect.top + delta[1],
        right: rect.right + delta[2],
        bottom: rect.bottom + delta[3],
    }
}

/// Model a measured change with unchanged nonclient insets. All four deltas are
/// relative to the original rectangle, not to a moving pointer/frame origin.
fn resized(original: &WindowSnapshot, delta: [i32; 4], generation: u64) -> WindowSnapshot {
    let mut sample = original.clone();
    sample.window = shifted(original.window, delta);
    sample.client = shifted(original.client, delta);
    sample.layout_revision += generation;
    sample.position_revision += u64::from(delta[0] != 0 || delta[1] != 0);
    sample.input_revision += generation;
    sample.revision += generation;
    sample
}

fn release(measured: WindowSnapshot, at: Instant) -> Released {
    Released {
        identity: GestureIdentity::new(
            Query {
                presented_landings: false,
                layout_generation: None,
                connection: 7,
                request: RequestId::new(9).unwrap(),
                attachment: 11,
                mapping: 13,
                window: measured.id.value(),
                point: [10, 10],
                scene: 0,
            },
            RequestId::new(8).unwrap(),
            measured.id,
            5,
            17,
            0,
            0,
            0,
            None,
        ),
        up: RequestId::new(19).unwrap(),
        motion: Motion::Translating,
        measured,
        terminal: None,
        measured_delivered: false,
        at,
    }
}

#[test]
fn non_resize_move_admits_dpi_rounded_translation_while_border_resize_stays_resizing() {
    samples(|orig, _| {
        // High-DPI window drag moves (+16, +3) while rounding width/height by +2px,
        // admitted as Translating regardless of allow_resize.
        let rounded_move = resized(&orig, [16, 3, 18, 5], 1);
        assert_eq!(
            Motion::Undecided.observe(&orig, &rounded_move, false),
            Some(Motion::Translating)
        );
        assert_eq!(
            Motion::Undecided.observe(&orig, &rounded_move, true),
            Some(Motion::Translating)
        );
        assert!(Motion::Translating.admits(&orig, &orig, &rounded_move));
        // A border resize with right edge anchored stays Resizing when allow_resize = true
        // and is rejected (never misclassified as Translating) when allow_resize = false.
        let left_resize = resized(&orig, [20, 0, 0, 0], 1);
        assert!(matches!(
            Motion::Undecided.observe(&orig, &left_resize, true),
            Some(Motion::Resizing(_))
        ));
        assert_eq!(Motion::Undecided.observe(&orig, &left_resize, false), None);
    });
}

#[test]
fn maximized_content_can_keep_its_press_without_authorizing_native_frame_motion() {
    samples(|mut first, second| {
        first.maximized = true;
        assert!(resize::same_content_frame(&first, &first));
        assert!(!resize::same_frame(&first, &first));
        assert!(Motion::Undecided.observe(&first, &first, true).is_none());
        for changed in [
            WindowSnapshot {
                maximized: false,
                ..first.clone()
            },
            WindowSnapshot {
                foreground: false,
                ..first.clone()
            },
            WindowSnapshot {
                enabled: false,
                ..first.clone()
            },
            WindowSnapshot {
                visible: false,
                ..first.clone()
            },
            WindowSnapshot {
                minimized: true,
                ..first.clone()
            },
            WindowSnapshot {
                maximized: true,
                ..second
            },
        ] {
            assert!(!resize::same_content_frame(&first, &changed));
        }
    });
}

#[test]
fn final_motion_receipt_survives_foreign_failures_and_plain_hover() {
    samples(|measured, _| {
        let now = Instant::now();
        let keys = anyremote_input::KeyboardState {
            epoch: 17,
            synchronized: true,
            pressed: Vec::new(),
        };
        let up = InputRequest {
            id: RequestId::new(19).unwrap(),
            attachment: 11,
            gesture: None,
            observe_root_drag: None,
            observe_root_resize: false,
            command: InputCommand::Button {
                epoch: 17,
                mapping_id: 13,
                point: [10, 10],
                button: anyremote_session::Button::Left,
                down: false,
            },
        };
        let mut hover = up.clone();
        hover.id = RequestId::new(20).unwrap();
        hover.command = InputCommand::PointerMove {
            epoch: 17,
            mapping_id: 13,
            point: [12, 11],
        };
        let mut state = State {
            released: Some(release(measured.clone(), now)),
            ..Default::default()
        };
        assert!(state.prepare_release(7, &hover).is_none());
        assert!(state.prepare_release(8, &up).is_none());
        state.record_released_input(8, &up, false, None);
        let mut foreign = up.clone();
        foreign.attachment += 1;
        state.record_released_input(7, &foreign, false, None);
        let mut stale = up.clone();
        stale.id = RequestId::new(18).unwrap();
        if let InputCommand::Button { epoch, .. } = &mut stale.command {
            *epoch -= 1;
        }
        state.record_released_input(7, &stale, false, Some((&keys, false)));
        for applied in [true, false] {
            state.record_released_input(7, &hover, applied, Some((&keys, false)));
            assert!(state.released.is_some(), "pure hover consumed the receipt");
        }
        state.record_released_input(7, &up, true, Some((&keys, false)));
        assert_eq!(state.released.as_ref().unwrap().at, now);
        let frame = crate::window_stream::geometry(&measured, [0, 0]);
        assert_eq!(
            state.take_released_tags(&measured, &frame, now, &keys, false),
            Some((Some(RequestId::new(9).unwrap()), None))
        );

        // A real new operation or actual controller cleanup must still end the
        // old proof. Failed new input which left the controller intact cannot.
        let mut down = up.clone();
        down.id = RequestId::new(21).unwrap();
        if let InputCommand::Button { down, .. } = &mut down.command {
            *down = true;
        }
        state.released = Some(release(measured.clone(), now));
        state.record_released_input(7, &down, false, Some((&keys, false)));
        assert!(state.released.is_some());
        state.record_released_input(7, &down, true, Some((&keys, true)));
        assert!(state.released.is_none(), "new pressed operation");
        for changed in [
            None,
            Some((false, 17, false)),
            Some((true, 18, false)),
            Some((true, 17, true)),
        ] {
            state.released = Some(release(measured.clone(), now));
            let altered = changed.map(|(synchronized, epoch, left)| {
                (
                    anyremote_input::KeyboardState {
                        synchronized,
                        epoch,
                        pressed: Vec::new(),
                    },
                    left,
                )
            });
            state.record_released_input(
                7,
                &hover,
                false,
                altered.as_ref().map(|(keys, left)| (keys, *left)),
            );
            assert!(state.released.is_none(), "cleanup/epoch/held: {changed:?}");
        }
        state.released = Some(release(measured.clone(), now));
        state.record_released_input(7, &up, false, Some((&keys, false)));
        assert!(state.released.is_none(), "failed exact UP");
        let mut wheel = hover;
        wheel.command = InputCommand::Wheel {
            epoch: 17,
            mapping_id: 13,
            point: [10, 10],
            delta: 120,
            horizontal: false,
        };
        state.released = Some(release(measured.clone(), now));
        state.record_released_input(7, &wheel, true, Some((&keys, false)));
        assert!(state.released.is_none(), "new successful operation");

        // Measurement is scoped to the actual retained press, before any read.
        state.released = Some(release(measured.clone(), now));
        state.active = Some(Press {
            layout: None,
            identity: state.released.as_ref().unwrap().identity,
            original: measured,
            anchor: [10, 10],
            coord_ref_delta: [0, 0],
            coord_ref_remote: [10, 10],
            follow_root: true,
            follow_maximized_caption: false,
            observe_resize: false,
            caption_origin: false,
            motion: Motion::Translating,
            delivery: DeliveryLedger::default(),
        });
        assert!(state.prepare_release(8, &up).is_none());
        assert!(state.prepare_release(7, &foreign).is_none());
        assert!(state.prepare_release(7, &stale).is_none());
        assert!(state.released.is_some());
        assert!(state.prepare_release(7, &up).is_some());
        assert!(state.released.is_none());
    });
}

#[test]
fn measured_translation_after_fast_up_tags_only_the_exact_final_frame_once() {
    samples(|original, other| {
        // Physical +44,+22 was measured before UP; no frame for that position
        // has yet been delivered. The observed root loop is modeled here, not
        // entered on the private non-input desktop.
        let mut measured = resized(&original, [44, 22, 44, 22], 0);
        measured.position_revision += 1;
        measured.input_revision += 1;
        let motion = Motion::Undecided
            .observe(&original, &measured, false)
            .unwrap();
        assert_eq!(motion, Motion::Translating);
        let now = Instant::now();
        let keys = anyremote_input::KeyboardState {
            epoch: 17,
            synchronized: true,
            pressed: Vec::new(),
        };
        let frame = crate::window_stream::geometry(&measured, [0, 0]);
        let stale_frame = crate::window_stream::geometry(&original, [0, 0]);
        let mut state = State {
            released: Some(release(measured.clone(), now)),
            ..Default::default()
        };
        assert_eq!(
            state.take_released_tags(&measured, &stale_frame, now, &keys, false),
            None
        );
        assert!(
            state.released.is_some(),
            "old queued frame consumed the valid receipt"
        );
        assert_eq!(
            state.take_released_tags(
                &measured,
                &frame,
                now + Duration::from_millis(1),
                &keys,
                false
            ),
            Some((Some(RequestId::new(9).unwrap()), None))
        );
        assert_eq!(
            state.take_released_tags(
                &measured,
                &frame,
                now + Duration::from_millis(2),
                &keys,
                false
            ),
            None
        );

        let released = release(measured.clone(), now);
        assert_eq!(
            released.tags(&measured, now, &keys, true),
            None,
            "still held"
        );
        let mut wrong = keys.clone();
        wrong.synchronized = false;
        assert_eq!(
            released.tags(&measured, now, &wrong, false),
            None,
            "cleanup invalidated synchronization"
        );
        wrong = keys.clone();
        wrong.epoch += 1;
        assert_eq!(
            released.tags(&measured, now, &wrong, false),
            None,
            "another press"
        );
        assert_eq!(
            released.tags(&original, now, &keys, false),
            None,
            "old frame"
        );
        assert_eq!(
            released.tags(&other, now, &keys, false),
            None,
            "another strong root"
        );
        assert_eq!(
            released.tags(
                &measured,
                now + Duration::from_secs(1) + Duration::from_nanos(1),
                &keys,
                false
            ),
            None
        );

        // A later displacement, including an equal-geometry position ABA, is
        // outside this receipt. Never infer it from the final pointer request.
        let mut after = measured.clone();
        after.window = shifted(after.window, [3, 2, 3, 2]);
        after.client = shifted(after.client, [3, 2, 3, 2]);
        assert_eq!(released.tags(&after, now, &keys, false), None);
        after = measured.clone();
        after.position_revision += 2;
        assert_eq!(released.tags(&after, now, &keys, false), None);
        state.released = Some(release(measured.clone(), now));
        assert_eq!(
            state.take_released_tags(&after, &stale_frame, now, &keys, false),
            None
        );
        assert!(
            state.released.is_none(),
            "native change must end receipt even when frame is stale"
        );
        assert_eq!(
            state.take_released_tags(&measured, &frame, now, &keys, false),
            None,
            "returning geometry cannot re-arm an ended receipt"
        );
        state.released = Some(release(measured.clone(), now));
        after = measured.clone();
        after.foreground = false;
        assert_eq!(
            state.take_released_tags(&after, &stale_frame, now, &keys, false),
            None
        );
        assert!(
            state.released.is_none(),
            "known focus loss must end the receipt"
        );
        state.released = Some(release(measured.clone(), now));
        state.clear_released();
        assert_eq!(
            state.take_released_tags(&measured, &frame, now, &keys, false),
            None,
            "cancelled gesture"
        );
    });
}

#[test]
fn released_resize_and_translation_tags_are_mutually_exclusive() {
    samples(|original, _| {
        let measured = resized(&original, [0, -20, 30, 0], 1);
        let now = Instant::now();
        let keys = anyremote_input::KeyboardState {
            epoch: 17,
            synchronized: true,
            pressed: Vec::new(),
        };
        let frame = crate::window_stream::geometry(&measured, [0, 0]);
        let mut released = release(measured.clone(), now);
        released.motion = Motion::Undecided
            .observe(&original, &measured, true)
            .unwrap();
        assert!(matches!(released.motion, Motion::Resizing(_)));
        let mut state = State {
            released: Some(released),
            ..Default::default()
        };
        assert_eq!(
            state.take_released_tags(&measured, &frame, now, &keys, false),
            Some((None, Some(RequestId::new(9).unwrap())))
        );
        assert_eq!(
            state.take_released_tags(&measured, &frame, now, &keys, false),
            None
        );
        let mut unmeasured = release(original.clone(), now);
        unmeasured.motion = Motion::Undecided;
        assert_eq!(
            unmeasured.tags(&original, now, &keys, false),
            None,
            "no observed motion"
        );
    });
}

#[test]
fn measured_edges_allow_inward_outward_and_all_corners() {
    samples(|original, _| {
        for edge in [
            [1, 0, 0, 0],
            [0, 1, 0, 0],
            [0, 0, 1, 0],
            [0, 0, 0, 1],
            [1, 1, 0, 0],
            [0, 1, 1, 0],
            [1, 0, 0, 1],
            [0, 0, 1, 1],
        ] {
            for distance in [-24, 24] {
                let delta = edge.map(|axis| axis * distance);
                let current = resized(&original, delta, 1);
                let motion = Motion::Undecided
                    .observe(&original, &current, true)
                    .unwrap();
                assert!(matches!(motion, Motion::Resizing(_)), "{delta:?}");
                assert!(motion.admits(&original, &original, &current));
                assert!(!motion.admits(&original, &current, &current));
                assert_eq!(Motion::Undecided.observe(&original, &current, false), None);
            }
        }
    });
}

#[test]
fn return_to_original_size_keeps_the_fixed_edges_and_allows_reversal() {
    samples(|original, _| {
        let grown = resized(&original, [0, 0, 40, 30], 1);
        let motion = Motion::Undecided.observe(&original, &grown, true).unwrap();
        let returned = resized(&original, [0, 0, 0, 0], 2);
        assert_eq!(motion.observe(&original, &returned, true), Some(motion));
        assert!(motion.admits(&original, &grown, &returned));
        let inward = resized(&original, [0, 0, -20, -15], 3);
        assert_eq!(motion.observe(&original, &inward, true), Some(motion));
        assert!(motion.admits(&original, &returned, &inward));
        for delta in [
            [-10, 0, 0, 0],
            [0, -10, 0, 0],
            [10, 0, 50, 30],
            [0, 10, 40, 40],
        ] {
            assert_eq!(
                motion.observe(&original, &resized(&original, delta, 4), true),
                None,
                "changed fixed edge or translated axis: {delta:?}"
            );
        }
    });
}

#[test]
fn translation_cannot_switch_to_resize_or_bridge_an_equal_geometry_aba() {
    samples(|original, _| {
        let mut translated = resized(&original, [30, -20, 30, -20], 0);
        translated.position_revision += 1;
        translated.input_revision += 1;
        let motion = Motion::Undecided
            .observe(&original, &translated, false)
            .unwrap();
        assert_eq!(motion, Motion::Translating);
        assert!(motion.admits(&original, &original, &translated));
        let grown = resized(&original, [0, 0, 30, 0], 1);
        assert_eq!(motion.observe(&original, &grown, true), None);
        assert_eq!(
            Motion::Undecided.observe(&original, &resized(&original, [10, 0, 40, 0], 1), true),
            None
        );
        let mut returned = original.clone();
        returned.position_revision = translated.position_revision + 1;
        returned.input_revision = translated.input_revision + 1;
        assert!(!motion.admits(&original, &original, &returned));
        let mut layout_aba = original.clone();
        layout_aba.layout_revision += 2;
        assert_eq!(
            Motion::Undecided.observe(&original, &layout_aba, true),
            None
        );
    });
}

#[test]
fn motion_rejects_another_root_or_changed_frame_authority() {
    samples(|original, other| {
        let current = resized(&original, [0, 0, 40, 30], 3);
        let motion = Motion::Undecided
            .observe(&original, &current, true)
            .unwrap();
        let mut cases = Vec::new();
        macro_rules! changed {
            ($field:ident, $value:expr) => {{
                let mut sample = current.clone();
                sample.$field = $value;
                cases.push(sample);
            }};
        }
        changed!(id, other.id);
        changed!(owner, Some(other.hwnd));
        changed!(foreground, false);
        changed!(visible, false);
        changed!(enabled, false);
        changed!(minimized, true);
        changed!(maximized, true);
        changed!(dpi, current.dpi + 24);
        let mut inset = current.clone();
        inset.client.top += 1;
        cases.push(inset);
        let mut empty = current.clone();
        empty.client.right = empty.client.left;
        cases.push(empty);
        for sample in cases {
            assert_eq!(motion.observe(&original, &sample, true), None, "{sample:?}");
            assert!(!motion.admits(&original, &sample, &current));
        }
    });
}

#[test]
fn retained_resize_frames_must_match_direction_and_layout_interval() {
    samples(|original, _| {
        let earlier = resized(&original, [0, 0, 10, 0], 1);
        let current = resized(&original, [0, 0, 40, 0], 3);
        let motion = Motion::Undecided
            .observe(&original, &current, true)
            .unwrap();
        assert!(motion.admits(&original, &earlier, &current));
        let future = resized(&original, [0, 0, 50, 0], 4);
        assert!(!motion.admits(&original, &future, &current));
        let wrong_side = resized(&original, [-10, 0, 0, 0], 1);
        assert!(!motion.admits(&original, &wrong_side, &current));
        let mut before_press = earlier.clone();
        before_press.layout_revision = original.layout_revision - 1;
        assert!(!motion.admits(&original, &before_press, &current));
        assert!(!Motion::Undecided.admits(&original, &earlier, &current));
    });
}

#[test]
fn released_frame_is_exact_and_expires_without_extending_the_deadline() {
    samples(|original, other| {
        let measured = resized(&original, [0, -20, 30, 0], 1);
        let at = Instant::now();
        let released = release(measured.clone(), at);
        assert!(released.matches(&measured, at));
        assert!(released.matches(&measured, at + Duration::from_secs(1)));
        assert!(!released.matches(
            &measured,
            at + Duration::from_secs(1) + Duration::from_nanos(1)
        ));
        assert!(!released.matches(&measured, at + Duration::from_secs(5)));
        assert_eq!(released.at, at);
        // A delayed non-geometric WinEvent is allowed; position/layout ABA is not.
        let mut late = measured.clone();
        late.input_revision += 1;
        late.revision += 1;
        assert!(released.matches(&late, at + Duration::from_millis(100)));
        let mut cases = Vec::new();
        macro_rules! changed {
            ($field:ident, $value:expr) => {{
                let mut sample = measured.clone();
                sample.$field = $value;
                cases.push(sample);
            }};
        }
        changed!(id, other.id);
        changed!(owner, Some(other.hwnd));
        changed!(position_revision, measured.position_revision + 2);
        changed!(layout_revision, measured.layout_revision + 2);
        changed!(dpi, measured.dpi + 24);
        changed!(foreground, false);
        changed!(visible, false);
        changed!(enabled, false);
        changed!(minimized, true);
        changed!(maximized, true);
        let mut moved = measured.clone();
        moved.window = shifted(moved.window, [1, 1, 1, 1]);
        moved.client = shifted(moved.client, [1, 1, 1, 1]);
        cases.push(moved);
        let mut insets = measured.clone();
        insets.client.left += 1;
        cases.push(insets);
        for sample in cases {
            assert!(
                !released.matches(&sample, at + Duration::from_millis(1)),
                "{sample:?}"
            );
        }
    });
}

#[test]
fn replacement_window_cannot_complete_the_old_release_even_at_identical_geometry() {
    run(|| {
        let _pixels = native::PhysicalPixels::new().unwrap();
        let tracker = WindowTracker::new().unwrap();
        let first = Window::new();
        let original = tracker.track(first.0).unwrap();
        let mut measured = snapshot(&original);
        measured.foreground = true;
        let at = Instant::now();
        let released = release(measured.clone(), at);
        drop(first);
        assert!(original.validate().is_err());
        let replacement = Window::new();
        let live = tracker.track(replacement.0).unwrap();
        let mut sample = snapshot(&live);
        assert_ne!(sample.id, measured.id);
        sample.foreground = true;
        sample.window = measured.window;
        sample.client = measured.client;
        sample.position_revision = measured.position_revision;
        sample.layout_revision = measured.layout_revision;
        sample.input_revision = measured.input_revision;
        assert!(!released.matches(&sample, at));
    });
}

#[path = "source_capture_tests.rs"]
mod capture;

#[path = "source_drag/terminal_translation_tests.rs"]
mod terminal;
