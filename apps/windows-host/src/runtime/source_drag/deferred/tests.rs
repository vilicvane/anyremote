//! Real private HWND lifetime/catalog seals and Runtime queues. The held input
//! snapshot and commit callback are explicit models: no SendInput, activation,
//! native capture, WGC or default-desktop window is used by these tests.
use super::*;
use crate::runtime::cleanup::tests::{broker_runtime, native_test_desktop};
use anyremote_windows_control::Error as ControlError;
use std::cell::Cell;
use windows::core::w;

#[path = "root_release_tests.rs"]
mod root_release;

struct Window(HWND);
impl Window {
    fn new() -> Self {
        // SAFETY: own hidden HWND on the fixture's private, non-input desktop.
        Self(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("held move fixture"),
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
        // SAFETY: the fixture destroys only its own same-thread HWND.
        unsafe { DestroyWindow(self.0).unwrap() };
    }
}

fn run(test: impl FnOnce() + Send + 'static) {
    native_test_desktop::run(move || {
        #[link(name = "imm32")]
        unsafe extern "system" {
            fn ImmDisableIME(thread: u32) -> windows::core::BOOL;
        }
        // SAFETY: this fresh test thread has no text/input and has not yet
        // created its first HWND. Do not leave an implicit IME desktop owner.
        assert!(unsafe { ImmDisableIME(GetCurrentThreadId()).as_bool() });
        test();
    });
}

fn seal(runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        runtime.observe();
        if runtime.catalog_fault.is_none()
            && runtime.observation_recovery.is_none()
            && runtime.observed == runtime.tracker.revision()
            && runtime.observed_desktop_revision == runtime.desktop_catalog_revision()
        {
            return;
        }
        assert!(Instant::now() < deadline, "private catalog did not seal");
        thread::yield_now();
    }
}

fn scope(runtime: &Runtime, target: &TrackedWindow) -> Scope {
    let connection = *runtime.clients.keys().next().unwrap();
    let app = runtime.catalog.members[&target.id().value()].app_id;
    Scope {
        identity: GestureIdentity::new(
            Query {
                connection,
                request: RequestId::new(19).unwrap(),
                attachment: 17,
                mapping: 23,
                window: target.id().value(),
                point: [10, 20],
                layout_generation: None,
                presented_landings: false,
                scene: runtime.input_scene_generation,
            },
            RequestId::new(18).unwrap(),
            target.id(),
            app,
            29,
            runtime.authority.info().revision,
            runtime.input_desktop.current().revision,
            runtime.input_scene_generation,
            None,
        ),
        input: anyremote_session::InputSnapshot {
            keyboard: anyremote_session::KeyboardState {
                epoch: 29,
                synchronized: true,
                pressed: Vec::new(),
            },
            buttons: vec![anyremote_session::Button::Left],
        },
    }
}

fn motion(scope: &Scope, id: u64) -> InputRequest {
    InputRequest {
        id: RequestId::new(id).unwrap(),
        attachment: scope.attachment(),
        gesture: None,
        observe_root_drag: Some(scope.hit()),
        observe_root_resize: false,
        command: InputCommand::PointerMove {
            epoch: scope.input.keyboard.epoch,
            mapping_id: scope.mapping_floor(),
            point: [10, 20],
        },
    }
}

fn replies(events: &mut mpsc::Receiver<Outbound>) -> Vec<(u64, bool)> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            Outbound::Input(ServerEvent::InputResult {
                request_id,
                outcome,
                ..
            }) => Some((request_id.get(), matches!(outcome, InputOutcome::Accepted))),
            _ => None,
        })
        .collect()
}

#[test]
fn unadvertised_gesture_cannot_fall_through_to_ordinary_input() {
    run(|| {
        let (mut runtime, _peer, mut events, attachment) = broker_runtime(false, false);
        let connection = *runtime.clients.keys().next().unwrap();
        let press = RequestId::new(101).unwrap();
        let request = InputRequest {
            id: press,
            attachment,
            gesture: Some(anyremote_session::PointerGestureSample {
                press,
                over: Some(anyremote_session::MappedPointerPoint {
                    attachment,
                    mapping_id: 3,
                    point: [0, 0],
                }),
            }),
            observe_root_drag: None,
            observe_root_resize: false,
            command: InputCommand::BeginClick {
                sequence: 1,
                epoch: 2,
                mapping_id: 3,
                point: [0, 0],
                button: anyremote_session::Button::Left,
            },
        };
        request.validate().unwrap();
        runtime.input(connection, &request);
        assert!(
            matches!(events.try_recv(), Ok(Outbound::Input(ServerEvent::InputResult {
            request_id, outcome: InputOutcome::Rejected { error }, state: None, cleanup: None, ..
        })) if request_id == press && error.message == "mapped pointer gestures were not negotiated")
        );
        assert!(
            runtime.hit_tests.drag.active.is_none() && runtime.hit_tests.drag.pending.is_none()
        );
        assert!(events.try_recv().is_err());
    });
}

/// Records a commit only after a successful real read. Acceptance here is a
/// modeled controller result; this tests the actor's terminal delivery, not OS
/// injection. Prewrite classification is the same predicate as input_once.
fn attempt(
    runtime: &mut Runtime,
    scope: &Scope,
    request: &InputRequest,
    reads: &Cell<usize>,
    commits: &RefCell<Vec<u64>>,
    read: impl FnOnce() -> Result<WindowSnapshot>,
) -> bool {
    reads.set(reads.get() + 1);
    let result = read().map(|_| None);
    if prewrite_pending(Some(scope), Some(scope), &result) {
        return false;
    }
    if result.is_ok() {
        commits.borrow_mut().push(request.id.get());
    }
    runtime.input_event(
        scope.connection(),
        ServerEvent::InputResult {
            request_id: request.id,
            attachment: request.attachment,
            sequence: None,
            outcome: match result {
                Ok(_) => InputOutcome::Accepted,
                Err(error) => InputOutcome::Rejected {
                    error: Runtime::failure(ErrorCode::InputRejected, error),
                },
            },
            state: Some(scope.input.clone()),
            cleanup: None,
        },
    );
    true
}

#[test]
fn prewrite_move_waits_for_a_real_seal_then_replies_once_in_order() {
    run(|| {
        let window = Window::new();
        let (mut runtime, _peer, mut events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        let reads = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        runtime.input_with(
            scope.connection(),
            &motion(&scope, 31),
            |_| Some(scope.clone()),
            |rt, _, req| {
                attempt(rt, &scope, req, &reads, &commits, || {
                    prewrite_read(|| Err(ControlError::StateChanged))
                })
            },
        );
        assert!(runtime.hit_tests.drag.pending.is_some());
        assert_eq!(reads.get(), 1);
        assert!(commits.borrow().is_empty());
        assert!(replies(&mut events).is_empty());
        let deadline = runtime.held_move_deadline().unwrap();
        for id in [32, 33] {
            runtime.input_with(
                scope.connection(),
                &motion(&scope, id),
                |_| Some(scope.clone()),
                |_, _, _| panic!("MOVE overtook pending input"),
            );
        }
        assert_eq!(runtime.held_move_deadline(), Some(deadline));
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("same observation must not retry"),
        );
        native_test_desktop::state_change_marker(&runtime.tracker, &target);
        assert_ne!(runtime.observed, runtime.tracker.revision());
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("raw counter is not a sealed observation"),
        );
        seal(&mut runtime);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, req| {
                attempt(rt, &scope, req, &reads, &commits, || {
                    prewrite_read(|| target.snapshot())
                })
            },
        );
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(&*commits.borrow(), &[31, 32, 33]);
        assert_eq!(replies(&mut events), [(31, true), (32, true), (33, true)]);
        assert_eq!(reads.get(), 4);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("completed input replayed"),
        );
        assert!(replies(&mut events).is_empty());
    });
}

#[test]
fn only_an_explicit_prewrite_error_with_unchanged_ownership_can_wait() {
    run(|| {
        let window = Window::new();
        let replacement = Window::new();
        let (mut runtime, _peer, _, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        let other = runtime.tracker.track(replacement.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let before = scope(&runtime, &target);
        let prewrite: Result<Option<u64>> = prewrite_read(|| Err(ControlError::StateChanged));
        assert!(prewrite_pending(Some(&before), Some(&before), &prewrite));
        let postwrite = Err(ControlError::StateChanged.into());
        assert!(!prewrite_pending(Some(&before), Some(&before), &postwrite));
        assert!(!prewrite_pending(Some(&before), Some(&before), &Ok(None)));
        assert!(!prewrite_pending(Some(&before), None, &prewrite));
        assert!(!prewrite_pending(None, None, &prewrite));
        for field in 0..8 {
            let mut after = before.clone();
            match field {
                0 => after.identity_mut().root = other.id(),
                1 => after.input.keyboard.synchronized = false,
                2 => after.input.keyboard.epoch += 1,
                3 => after.input.buttons.clear(),
                4 => after.identity_mut().authority += 1,
                5 => after.identity_mut().desktop += 1,
                6 => after.identity_mut().app += 1,
                _ => after.identity_mut().hit = RequestId::new(99).unwrap(),
            }
            assert!(
                !prewrite_pending(Some(&before), Some(&after), &prewrite),
                "changed field {field}"
            );
        }
    });
}

#[test]
fn up_release_and_disconnect_do_not_wait_for_an_observation() {
    run(|| {
        let window = Window::new();
        let (mut runtime, _peer, old_events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        // Model a saturated held-MOVE lane while retaining the real event
        // sink. UP must not need a spare queue slot or a fresh catalog seal.
        let (sender, larger_events) = mpsc::channel(128);
        runtime.clients.get_mut(&scope.connection()).unwrap().events = sender.into();
        drop(old_events);
        let mut events = larger_events;
        for command in [
            InputCommand::Button {
                epoch: scope.input.keyboard.epoch,
                mapping_id: scope.mapping_floor(),
                point: [10, 20],
                button: anyremote_session::Button::Left,
                down: false,
            },
            InputCommand::Release,
        ] {
            let mut pending = Pending::new(
                scope.clone(),
                motion(&scope, 100),
                runtime.observation_generation,
                Instant::now(),
            );
            for id in 101..100 + CAPACITY as u64 {
                assert!(pending.push(motion(&scope, id), Instant::now()));
            }
            runtime.hit_tests.drag.pending = Some(pending);
            let mut release = motion(&scope, 42);
            release.observe_root_drag = None;
            release.command = command;
            let explicit = matches!(release.command, InputCommand::Release);
            let mut stale = release.clone();
            stale.command = InputCommand::Button {
                epoch: scope.input.keyboard.epoch - 1,
                mapping_id: scope.mapping_floor(),
                point: [10, 20],
                button: anyremote_session::Button::Left,
                down: false,
            };
            runtime.input_with(
                scope.connection(),
                &stale,
                |_| Some(scope.clone()),
                |_, _, _| panic!("old UP disturbed the current held gesture"),
            );
            assert_eq!(replies(&mut events), [(stale.id.get(), false)]);
            assert!(runtime.hit_tests.drag.pending.is_some());
            let called = Cell::new(0);
            runtime.input_with(
                scope.connection(),
                &release,
                |_| Some(scope.clone()),
                |rt, _, req| {
                    assert!(
                        rt.hit_tests.drag.pending.is_none(),
                        "release must pass the barrier immediately"
                    );
                    assert_eq!(req.id, release.id);
                    called.set(called.get() + 1);
                    true
                },
            );
            assert_eq!(
                called.get(),
                usize::from(explicit),
                "normal UP would drop at the stale point"
            );
            runtime.advance_held_moves_with(
                |_| panic!("UP or Release must not leave a deferred lane"),
                |_, _, _| panic!("UP or Release executed twice"),
            );
            let expected: Vec<_> = (100..100 + CAPACITY as u64)
                .map(|id| (id, false))
                .chain((!explicit).then_some((release.id.get(), false)))
                .collect();
            assert_eq!(replies(&mut events), expected);
        }
        let cleanup_before = runtime.release_view();
        runtime.hit_tests.drag.pending = Some(Pending::new(
            scope.clone(),
            motion(&scope, 43),
            runtime.observation_generation,
            Instant::now(),
        ));
        assert_eq!(
            runtime.release_view(),
            cleanup_before,
            "queue cancellation must not upgrade the actual cleanup result"
        );
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(43, false)]);
        runtime.hit_tests.drag.pending = Some(Pending::new(
            scope.clone(),
            motion(&scope, 45),
            runtime.observation_generation,
            Instant::now(),
        ));
        runtime.advance_input_scene("mapped layout changed");
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(45, false)]);
        runtime.hit_tests.drag.pending = Some(Pending::new(
            scope.clone(),
            motion(&scope, 44),
            runtime.observation_generation,
            Instant::now(),
        ));
        runtime.disconnect(scope.connection());
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(44, false)]);
    });
}

#[test]
fn ordinary_untagged_input_keeps_the_single_immediate_dispatch() {
    run(|| {
        let window = Window::new();
        let (mut runtime, _peer, mut events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        let mut request = motion(&scope, 81);
        request.observe_root_drag = None;
        assert!(!scope.matches(scope.connection(), &request));
        assert!(
            runtime
                .held_motion_scope(scope.connection(), &request)
                .is_none()
        );
        let called = Cell::new(0);
        runtime.input_with(
            scope.connection(),
            &request,
            |_| panic!("ordinary input must not query held queue scope"),
            |_, connection, actual| {
                assert_eq!(connection, scope.connection());
                assert_eq!(actual, &request);
                called.set(called.get() + 1);
                true
            },
        );
        assert_eq!(called.get(), 1);
        assert!(runtime.hit_tests.drag.pending.is_none());
        runtime.advance_held_moves_with(
            |_| panic!("ordinary input left a held lane"),
            |_, _, _| panic!("ordinary input replayed"),
        );
        // The unchanged real input path also delivers its ordinary rejection
        // immediately for this deliberately unattached target. No controller
        // or native input is created to test that behavior.
        runtime.input(scope.connection(), &request);
        assert_eq!(replies(&mut events), [(81, false)]);
        assert!(runtime.hit_tests.drag.pending.is_none());
    });
}

#[test]
fn a_terminal_controller_error_is_never_replayed_even_if_it_says_state_changed() {
    run(|| {
        let window = Window::new();
        let (mut runtime, _peer, mut events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        let live = RefCell::new(Some(scope.clone()));
        let reads = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        let mut pending = Pending::new(
            scope.clone(),
            motion(&scope, 71),
            runtime.observation_generation,
            Instant::now(),
        );
        assert!(pending.push(motion(&scope, 72), Instant::now()));
        runtime.hit_tests.drag.pending = Some(pending);
        native_test_desktop::state_change_marker(&runtime.tracker, &target);
        seal(&mut runtime);
        runtime.advance_held_moves_with(
            |_| live.borrow().clone(),
            |rt, _, req| {
                assert_eq!(req.id.get(), 71);
                // An actual controller error may already have injected or released.
                // It is deliberately NOT produced through prewrite_read.
                let done = attempt(rt, &scope, req, &reads, &commits, || {
                    Err(ControlError::StateChanged.into())
                });
                assert!(done);
                live.borrow_mut().take(); // Model the controller's loss of sync.
                done
            },
        );
        assert_eq!(reads.get(), 1);
        assert!(commits.borrow().is_empty());
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(71, false), (72, false)]);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("terminal error resurrected"),
        );
    });
}

#[test]
fn fixed_deadline_capacity_and_changed_scope_never_replay_old_moves() {
    run(|| {
        let window = Window::new();
        let (mut runtime, _peer, mut events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        let now = Instant::now();
        let mut pending = Pending::new(
            scope.clone(),
            motion(&scope, 51),
            runtime.observation_generation,
            now,
        );
        for id in 52..51 + CAPACITY as u64 {
            assert!(pending.push(motion(&scope, id), Instant::now()));
        }
        assert!(!pending.push(motion(&scope, 200), Instant::now()));
        assert_eq!(pending.requests.len(), CAPACITY);
        assert_eq!(pending.deadline(), now + BUDGET);
        // Only one rejected event is needed here; queue capacity itself is
        // proved above without overflowing the fixture's small event channel.
        pending.requests.truncate(1);
        pending.requests.front_mut().unwrap().deadline = Instant::now();
        runtime.hit_tests.drag.pending = Some(pending);
        runtime.advance_held_moves_with(|_| Some(scope.clone()), |_, _, _| panic!("expired write"));
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(51, false)]);
        runtime.hit_tests.drag.pending = Some(Pending::new(
            scope.clone(),
            motion(&scope, 52),
            runtime.observation_generation,
            Instant::now(),
        ));
        runtime.advance_held_moves_with(
            |_| None,
            |_, _, _| panic!("changed or cleanup owner replayed"),
        );
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert_eq!(replies(&mut events), [(52, false)]);
        runtime.hit_tests.drag.pending = Some(Pending::new(
            scope.clone(),
            motion(&scope, 53),
            runtime.observation_generation,
            Instant::now(),
        ));
        drop(window);
        assert!(target.validate().is_err());
        runtime.advance_held_moves_with(
            |_| target.validate().ok().map(|_| scope.clone()),
            |_, _, _| panic!("closed HWND replayed"),
        );
        assert_eq!(replies(&mut events), [(53, false)]);
    });
}
