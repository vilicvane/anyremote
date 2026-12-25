//! The root loop and held button are models. HWND identity, catalog seals,
//! actor queues and correlated replies are real; these tests send no input.
use super::*;

#[path = "modifier_tests.rs"]
mod modifier_tests;
#[path = "text_tests.rs"]
mod text_tests;

fn with_pending(
    test: impl FnOnce(&mut Runtime, &TrackedWindow, &Scope, &mut mpsc::Receiver<Outbound>)
    + Send
    + 'static,
) {
    run(move || {
        let window = Window::new();
        let (mut runtime, _peer, old_events, _) = broker_runtime(false, false);
        let target = runtime.tracker.track(window.0).unwrap();
        runtime.catalog.authorize(target.clone(), false).unwrap();
        seal(&mut runtime);
        let scope = scope(&runtime, &target);
        let (sender, mut events) = mpsc::channel(128);
        runtime.clients.get_mut(&scope.connection()).unwrap().events = sender.into();
        drop(old_events);
        runtime.input_with(
            scope.connection(),
            &motion(&scope, 100),
            |_| Some(scope.clone()),
            |rt, _, request| {
                let reads = Cell::new(0);
                let commits = RefCell::new(Vec::new());
                let done = attempt(rt, &scope, request, &reads, &commits, || {
                    prewrite_read(|| Err(ControlError::StateChanged))
                });
                assert!(!done);
                assert_eq!(reads.get(), 1);
                assert!(commits.borrow().is_empty());
                done
            },
        );
        assert!(runtime.hit_tests.drag.pending.is_some());
        assert!(replies(&mut events).is_empty());
        test(&mut runtime, &target, &scope, &mut events);
    });
}

fn left_up(scope: &Scope) -> InputRequest {
    let mut request = motion(scope, 200);
    request.observe_root_drag = None;
    request.command = InputCommand::Button {
        epoch: scope.input.keyboard.epoch,
        mapping_id: scope.mapping_floor(),
        point: [10, 20],
        button: anyremote_session::Button::Left,
        down: false,
    };
    request
}

#[test]
fn a_long_drag_expires_only_input_that_has_actually_waited_the_full_budget() {
    with_pending(|runtime, target, scope, _| {
        let first_deadline = runtime.held_move_deadline().unwrap();
        let second_received = first_deadline - BUDGET / 2;
        let pending = runtime.hit_tests.drag.pending.as_mut().unwrap();
        pending
            .queue_move(
                scope.connection(),
                &motion(scope, 101),
                true,
                second_received,
            )
            .unwrap();
        assert_eq!(pending.deadline(), first_deadline);

        native_test_desktop::state_change_marker(&runtime.tracker, target);
        seal(runtime);
        let mut attempts = Vec::new();
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, request| {
                attempts.push(request.id.get());
                request.id.get() == 100
            },
        );
        assert_eq!(attempts, [100, 101]);
        let pending = runtime.hit_tests.drag.pending.as_mut().unwrap();
        let second_deadline = second_received + BUDGET;
        assert_eq!(pending.deadline(), second_deadline);
        assert_eq!(
            pending.queue_move(
                scope.connection(),
                &motion(scope, 102),
                true,
                first_deadline
            ),
            Ok(())
        );
        assert_eq!(
            pending.queue_move(
                scope.connection(),
                &motion(scope, 103),
                true,
                second_deadline
            ),
            Err("held motion deadline expired")
        );
    });
}

#[test]
fn a_queue_interruption_identifies_the_incoming_sample_and_the_actual_deadline() {
    with_pending(|runtime, _, scope, _| {
        let pending = runtime.hit_tests.drag.pending.as_mut().unwrap();
        let before = pending.deadline() - Duration::from_millis(900);
        let mut request = motion(scope, 101);
        let conn = scope.connection();
        assert_eq!(pending.queue_move(conn, &request, true, before), Ok(()));
        assert_eq!(
            pending.queue_move(conn, &request, false, before),
            Err("held motion scope changed")
        );
        request.observe_root_drag = None;
        assert_eq!(
            pending.queue_move(conn, &request, true, before),
            Err("unbound move preceded pending motion")
        );
        assert_eq!(
            pending.queue_move(conn, &left_up(scope), true, before),
            Err("left up could not follow pending root motion")
        );
        request.command = InputCommand::Release;
        assert_eq!(
            pending.queue_move(conn, &request, true, before),
            Err("explicit input release")
        );
        assert_eq!(
            pending.queue_move(conn, &request, true, pending.deadline()),
            Err("held motion deadline expired")
        );
        assert_eq!(
            pending
                .requests
                .iter()
                .map(|r| r.request.id.get())
                .collect::<Vec<_>>(),
            [100, 101]
        );
    });
}

fn queue_up(runtime: &mut Runtime, target: &TrackedWindow, scope: &Scope) {
    assert!(
        runtime.queue_ordered_release_if(scope.connection(), &left_up(scope), |_, pending| {
            target.validate().is_ok() && pending == scope // Modeled same native root loop.
        })
    );
}

fn next_seal(runtime: &mut Runtime, target: &TrackedWindow) {
    native_test_desktop::state_change_marker(&runtime.tracker, target);
    seal(runtime);
}

#[test]
fn recovery_at_the_same_tracker_revision_resumes_the_ordered_move_and_up() {
    with_pending(|runtime, target, scope, events| {
        queue_up(runtime, target, scope);
        let revision = runtime.tracker.revision();
        let generation = runtime.observation_generation;
        runtime.observation_recovery = Some(ObservationRecovery::new(Instant::now()));
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("incomplete observation admitted input"),
        );
        seal(runtime);
        assert_eq!(runtime.observed, revision);
        assert_ne!(runtime.observation_generation, generation);
        let mut delivered = Vec::new();
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, request| {
                delivered.push(request.id.get());
                true
            },
        );
        assert_eq!(delivered, [100, 200]);
        assert!(runtime.hit_tests.drag.pending.is_none());
        assert!(replies(events).is_empty());
    });
}

#[test]
fn input_after_up_waits_in_order_and_cancellation_completes_each_request_once() {
    with_pending(|runtime, target, scope, events| {
        queue_up(runtime, target, scope);
        let mut text = motion(scope, 201);
        text.observe_root_drag = None;
        text.command = InputCommand::Text {
            epoch: scope.input.keyboard.epoch,
            command: anyremote_session::TextCommand::Open {
                window_id: scope.window(),
            },
        };
        let mut hover = motion(scope, 202);
        hover.observe_root_drag = None;
        let mut down = left_up(scope);
        down.id = RequestId::new(203).unwrap();
        if let InputCommand::Button { down: pressed, .. } = &mut down.command {
            *pressed = true;
        }
        let mut up = left_up(scope);
        up.id = RequestId::new(204).unwrap();
        for request in [&text, &hover, &down, &up] {
            runtime.input(scope.connection(), request);
        }
        assert!(events.try_recv().is_err());
        let queued = &runtime.hit_tests.drag.pending.as_ref().unwrap().following;
        assert_eq!(
            queued.iter().map(|r| r.id.get()).collect::<Vec<_>>(),
            [201, 202, 203, 204]
        );
        runtime.cancel_held_moves(
            Some(scope.connection()),
            Some(scope.attachment()),
            "view retired",
        );
        for id in [100, 200, 201, 202, 203, 204] {
            let Outbound::Input(reply) = events.try_recv().unwrap() else {
                panic!("wrong lane")
            };
            match reply {
                ServerEvent::TextResult {
                    request_id,
                    outcome: Err(_),
                    ..
                } if id == 201 => assert_eq!(request_id.get(), id),
                ServerEvent::InputResult {
                    request_id,
                    outcome: InputOutcome::Rejected { .. },
                    ..
                } if id != 201 => assert_eq!(request_id.get(), id),
                _ => panic!("unexpected response for request {id}"),
            }
        }
        assert!(events.try_recv().is_err());
    });
}

#[test]
fn full_move_lane_keeps_one_root_up_last_until_a_new_real_seal() {
    with_pending(|runtime, target, scope, events| {
        let deadline = runtime.held_move_deadline();
        for id in 101..100 + CAPACITY as u64 {
            runtime.input_with(
                scope.connection(),
                &motion(scope, id),
                |_| Some(scope.clone()),
                |_, _, _| panic!("queued MOVE entered native input"),
            );
        }
        assert_eq!(
            runtime
                .hit_tests
                .drag
                .pending
                .as_ref()
                .unwrap()
                .requests
                .len(),
            CAPACITY
        );
        queue_up(runtime, target, scope);
        assert_eq!(runtime.held_move_deadline(), deadline);
        assert_eq!(
            runtime
                .hit_tests
                .drag
                .pending
                .as_ref()
                .unwrap()
                .requests
                .len(),
            CAPACITY + 1
        );
        assert!(
            !runtime.queue_ordered_release_if(scope.connection(), &left_up(scope), |_, _| true)
        );
        let mut duplicate = left_up(scope);
        duplicate.id = RequestId::new(201).unwrap();
        runtime.input(scope.connection(), &duplicate);
        runtime.input(scope.connection(), &motion(scope, 202));
        assert_eq!(replies(events), [(201, false), (202, false)]);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("same seal released root UP"),
        );
        native_test_desktop::state_change_marker(&runtime.tracker, target);
        assert_ne!(runtime.observed, runtime.tracker.revision());
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("unsealed event released root UP"),
        );
        seal(runtime);
        let reads = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, request| {
                if is_left_up(request) {
                    assert_eq!(commits.borrow().len(), CAPACITY, "UP overtook MOVE");
                }
                attempt(rt, scope, request, &reads, &commits, || {
                    prewrite_read(|| target.snapshot())
                })
            },
        );
        let expected: Vec<_> = (100..100 + CAPACITY as u64).chain([200]).collect();
        assert_eq!(*commits.borrow(), expected);
        assert_eq!(
            replies(events),
            expected
                .into_iter()
                .map(|id| (id, true))
                .collect::<Vec<_>>()
        );
        assert!(runtime.hit_tests.drag.pending.is_none());
        runtime.advance_held_moves_with(|_| Some(scope.clone()), |_, _, _| panic!("UP replayed"));
        assert!(replies(events).is_empty());
    });
}

#[test]
fn typed_native_no_write_keeps_the_original_deadline_and_up_behind_moves() {
    with_pending(|runtime, target, scope, events| {
        runtime.input_with(
            scope.connection(),
            &motion(scope, 101),
            |_| Some(scope.clone()),
            |_, _, _| panic!("MOVE overtook no-write"),
        );
        queue_up(runtime, target, scope);
        let deadline = runtime.held_move_deadline();
        next_seal(runtime, target);
        let reads = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, request| {
                assert_eq!(request.id.get(), 100);
                // The try-move AwaitingObservation result is an explicit no-write,
                // distinct from a terminal InputController StateChanged error.
                attempt(rt, scope, request, &reads, &commits, || {
                    Err(awaiting_observation())
                })
            },
        );
        assert_eq!(reads.get(), 1);
        assert!(commits.borrow().is_empty());
        assert!(replies(events).is_empty());
        assert_eq!(runtime.held_move_deadline(), deadline);
        runtime.advance_held_moves_with(|_| Some(scope.clone()), |_, _, _| panic!("no new seal"));
        next_seal(runtime, target);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, request| {
                attempt(rt, scope, request, &reads, &commits, || {
                    prewrite_read(|| target.snapshot())
                })
            },
        );
        assert_eq!(*commits.borrow(), [100, 101, 200]);
        assert_eq!(replies(events), [(100, true), (101, true), (200, true)]);
        assert_eq!(reads.get(), 4);
    });
}

#[test]
fn terminal_slot_requires_same_press_left_up_and_live_scope() {
    with_pending(|runtime, target, scope, events| {
        let up = left_up(scope);
        assert!(!runtime.queue_ordered_release_if(scope.connection(), &up, |_, _| false));
        for changed in 0..7 {
            let mut request = up.clone();
            let mut connection = scope.connection();
            match changed {
                0 => connection += 1,
                1 => request.attachment += 1,
                2 => {
                    if let InputCommand::Button { epoch, .. } = &mut request.command {
                        *epoch -= 1;
                    }
                }
                3 => request.observe_root_drag = Some(RequestId::new(99).unwrap()),
                4 => {
                    if let InputCommand::Button { button, .. } = &mut request.command {
                        *button = anyremote_session::Button::Right;
                    }
                }
                5 => {
                    if let InputCommand::Button { mapping_id, .. } = &mut request.command {
                        *mapping_id = scope.mapping_floor() - 1;
                    }
                }
                _ => {
                    if let InputCommand::Button { down, .. } = &mut request.command {
                        *down = true;
                    }
                }
            }
            assert!(
                !runtime.queue_ordered_release_if(connection, &request, |_, _| true),
                "changed field {changed}"
            );
        }
        assert_eq!(
            runtime
                .hit_tests
                .drag
                .pending
                .as_ref()
                .unwrap()
                .requests
                .len(),
            1
        );
        let mut stale = up.clone();
        if let InputCommand::Button { epoch, .. } = &mut stale.command {
            *epoch -= 1;
        }
        runtime.input_with(
            scope.connection(),
            &stale,
            |_| Some(scope.clone()),
            |_, _, _| panic!("old epoch UP reached controller"),
        );
        assert_eq!(replies(events), [(200, false)]);
        assert!(runtime.hit_tests.drag.pending.is_some());
        queue_up(runtime, target, scope);
    });
}

#[test]
fn content_up_waits_for_the_last_move_and_then_the_drop_target_without_resending_moves() {
    with_pending(|runtime, target, scope, events| {
        for id in 101..=103 {
            runtime.input_with(
                scope.connection(),
                &motion(scope, id),
                |_| Some(scope.clone()),
                |_, _, _| panic!("MOVE overtook pending input"),
            );
        }
        // There is no GUI_INMOVESIZE on this private fixture. Receiving UP
        // reserves its slot; it does not authorize an injection at the old pixel.
        assert!(runtime.root_move_capture().is_err());
        assert!(runtime.queue_ordered_release_if(
            scope.connection(),
            &left_up(scope),
            |_, bound| bound == scope
        ));
        let attempts = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        next_seal(runtime, target);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, request| {
                attempt(rt, scope, request, &attempts, &commits, || {
                    if is_left_up(request) {
                        Err(awaiting_drop_target())
                    } else {
                        prewrite_read(|| target.snapshot())
                    }
                })
            },
        );
        assert_eq!(*commits.borrow(), [100, 101, 102, 103]);
        assert_eq!(
            replies(events),
            [(100, true), (101, true), (102, true), (103, true)]
        );
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |_, _, _| panic!("UP retried without evidence"),
        );
        next_seal(runtime, target);
        runtime.advance_held_moves_with(
            |_| Some(scope.clone()),
            |rt, _, request| {
                assert!(is_left_up(request));
                attempt(rt, scope, request, &attempts, &commits, || {
                    prewrite_read(|| target.snapshot())
                })
            },
        );
        assert_eq!(replies(events), [(200, true)]);
        assert_eq!(*commits.borrow(), [100, 101, 102, 103, 200]);
        assert_eq!(attempts.get(), 6);
    });
}

#[test]
fn expiry_scope_change_release_and_disconnect_cancel_the_queued_up() {
    for ended in 0..4 {
        with_pending(move |runtime, target, scope, events| {
            queue_up(runtime, target, scope);
            match ended {
                0 => {
                    runtime
                        .hit_tests
                        .drag
                        .pending
                        .as_mut()
                        .unwrap()
                        .requests
                        .front_mut()
                        .unwrap()
                        .deadline = Instant::now();
                    runtime.advance_held_moves_with(
                        |_| Some(scope.clone()),
                        |_, _, _| panic!("expired UP"),
                    );
                }
                1 => {
                    let mut changed = scope.clone();
                    changed.input.keyboard.epoch += 1;
                    runtime.advance_held_moves_with(
                        |_| Some(changed.clone()),
                        |_, _, _| panic!("new scope UP"),
                    );
                }
                2 => {
                    let mut release = left_up(scope);
                    release.id = RequestId::new(201).unwrap();
                    release.command = InputCommand::Release;
                    let called = Cell::new(0);
                    runtime.input_with(
                        scope.connection(),
                        &release,
                        |_| Some(scope.clone()),
                        |rt, _, request| {
                            assert!(rt.hit_tests.drag.pending.is_none());
                            assert!(matches!(request.command, InputCommand::Release));
                            called.set(called.get() + 1);
                            true
                        },
                    );
                    assert_eq!(called.get(), 1);
                }
                _ => runtime.disconnect(scope.connection()),
            }
            assert!(runtime.hit_tests.drag.pending.is_none());
            assert_eq!(replies(events), [(100, false), (200, false)], "end {ended}");
            runtime.advance_held_moves_with(
                |_| Some(scope.clone()),
                |_, _, _| panic!("cancelled UP replayed"),
            );
            assert!(replies(events).is_empty());
        });
    }
}

#[test]
fn actual_terminal_move_rejection_clears_the_press_before_any_queued_up() {
    with_pending(|runtime, target, scope, events| {
        runtime.hit_tests.drag.active = Some(Press {
            layout: None,
            identity: scope.identity,
            original: target.snapshot().unwrap(),
            anchor: [10, 20],
            coord_ref_delta: [0, 0],
            coord_ref_remote: [10, 20],
            observe_resize: false,
            follow_root: true,
            follow_maximized_caption: false,
            caption_origin: false,
            motion: Motion::Undecided,
            delivery: DeliveryLedger::default(),
        });
        queue_up(runtime, target, scope);
        next_seal(runtime, target);
        let attempts = Cell::new(0);
        runtime.advance_held_moves_with(
            |rt| rt.hit_tests.drag.active.as_ref().map(|_| scope.clone()),
            |rt, connection, request| {
                assert_eq!(
                    request.id.get(),
                    100,
                    "UP reached input after rejected MOVE"
                );
                attempts.set(attempts.get() + 1);
                // Real input_once rejects the deliberately unattached request
                // before native input, and clears the modeled Press itself.
                let done = rt.input_once(connection, request);
                assert!(done);
                assert!(rt.hit_tests.drag.active.is_none());
                done
            },
        );
        assert_eq!(attempts.get(), 1);
        assert_eq!(replies(events), [(100, false), (200, false)]);
        assert!(runtime.hit_tests.drag.pending.is_none());
    });
}

#[test]
fn authority_revoked_between_moves_rejects_the_remaining_move_and_up() {
    with_pending(|runtime, target, scope, events| {
        runtime.input_with(
            scope.connection(),
            &motion(scope, 101),
            |_| Some(scope.clone()),
            |_, _, _| panic!("MOVE overtook the pending gesture"),
        );
        queue_up(runtime, target, scope);
        next_seal(runtime, target);
        let authority = runtime.authority.info().revision;
        let cleanup_lease = runtime.state.snapshot().lease;
        assert!(matches!(cleanup_lease, LeaseState::Releasing { .. }));
        let reads = Cell::new(0);
        let commits = RefCell::new(Vec::new());
        runtime.advance_held_moves_with(
            |rt| rt.authority.allowed().then(|| scope.clone()),
            |rt, _, request| {
                assert_eq!(request.id.get(), 100, "input entered after revocation");
                let done = attempt(rt, scope, request, &reads, &commits, || {
                    prewrite_read(|| target.snapshot())
                });
                assert!(done);
                // The native loop/input remain models, but revocation and its
                // retirement path are real. This occurs while the actor owns
                // the local draining FIFO, before its next MOVE or terminal UP.
                rt.retire_for_shutdown().unwrap();
                assert!(!rt.authority.allowed());
                assert!(rt.authority.info().revision > authority);
                done
            },
        );
        assert_eq!(reads.get(), 1);
        assert_eq!(*commits.borrow(), [100]);
        assert_eq!(replies(events), [(100, true), (101, false), (200, false)]);
        assert!(runtime.hit_tests.drag.pending.is_none());
        runtime.advance_held_moves_with(
            |rt| rt.authority.allowed().then(|| scope.clone()),
            |_, _, _| panic!("revoked input replayed"),
        );
        assert!(replies(events).is_empty());
        // The fixture's inert broker has not confirmed its earlier release.
        // Cancelling this modeled gesture must not manufacture key cleanup.
        assert_eq!(runtime.state.snapshot().lease, cleanup_lease);
        assert!(matches!(
            runtime.poll_cleanup(false),
            CleanupResult::Pending { .. }
        ));
        assert_eq!(runtime.state.snapshot().lease, cleanup_lease);
    });
}
