use super::*;
use anyremote_session::{KeyIdentity, KeyboardEvent};

const RIGHT_CTRL: KeyIdentity = KeyIdentity {
    virtual_key: 0xa3,
    scan_code: 0x1d,
    extended: true,
};

fn control(scope: &Scope, id: u64, down: bool) -> InputRequest {
    let mut req = motion(scope, id);
    req.observe_root_drag = None;
    req.command = InputCommand::Keyboard {
        sequence: id,
        events: vec![KeyboardEvent::KeyEvent {
            epoch: scope.input.keyboard.epoch,
            key: RIGHT_CTRL,
            down,
            repeat: false,
            repeat_count: 1,
            system: false,
        }],
    };
    req
}

#[test]
fn modifier_transitions_between_moves_observe_wire_order_and_the_same_release() {
    with_pending(|rt, target, scope, _events| {
        let observed_keys = RefCell::new(Vec::new());
        let current = |_: &Runtime| {
            let mut live = scope.clone();
            live.input.keyboard.pressed = observed_keys.borrow().clone();
            Some(live)
        };
        for req in [
            control(scope, 101, true),
            motion(scope, 102),
            control(scope, 103, false),
            motion(scope, 104),
        ] {
            rt.input_with(scope.connection, &req, current, |_, _, _| {
                panic!("overtook first MOVE")
            });
        }
        queue_up(rt, target, scope);
        next_seal(rt, target);
        let mut order = Vec::new();
        rt.advance_held_moves_with(current, |_, _, req| {
            order.push((req.id.get(), observed_keys.borrow().len()));
            match req.id.get() {
                101 => observed_keys.borrow_mut().push(RIGHT_CTRL),
                103 => observed_keys.borrow_mut().clear(),
                _ => {}
            }
            true
        });
        assert_eq!(
            order,
            [(100, 0), (101, 0), (102, 1), (103, 1), (104, 0), (200, 0)]
        );
        assert!(rt.hit_tests.drag.pending.is_none());
    });
}

#[test]
fn modifier_cannot_hide_a_different_held_key_or_reauthorize_queued_up() {
    with_pending(|rt, target, scope, events| {
        let changed = Cell::new(false);
        rt.input_with(
            scope.connection,
            &control(scope, 101, true),
            |_| Some(scope.clone()),
            |_, _, _| panic!("overtook MOVE"),
        );
        queue_up(rt, target, scope);
        next_seal(rt, target);
        rt.advance_held_moves_with(
            |_| {
                let mut live = scope.clone();
                if changed.get() {
                    live.input.keyboard.pressed.push(KeyIdentity {
                        virtual_key: 0xa2,
                        scan_code: 0x1d,
                        extended: false,
                    });
                }
                Some(live)
            },
            |_, _, req| {
                assert_ne!(
                    req.id.get(),
                    200,
                    "unconfirmed keyboard state authorized UP"
                );
                changed.set(req.id.get() == 101);
                true
            },
        );
        assert!(changed.get());
        assert_eq!(replies(events), [(200, false)]);
    });
}

#[test]
fn active_press_survives_only_accepted_modifiers_in_its_own_epoch() {
    with_pending(|rt, target, scope, _events| {
        let make_press = || Press {
            layout: None,
            query: Query {
                presented_landings: false,
                layout_generation: None,
                connection: scope.connection,
                attachment: scope.attachment,
                window: scope.window,
                point: [10, 20],
                mapping: scope.mapping_floor,
                request: scope.hit,
            },
            original: target.snapshot().unwrap(),
            anchor: [10, 20],
            epoch: scope.input.keyboard.epoch,
            follow_root: false,
            observe_resize: false,
            caption_origin: false,
            motion: Motion::Undecided,
            delivery: DeliveryLedger::default(),
        };
        for case in [
            "accepted",
            "modifier up",
            "rejected",
            "other epoch",
            "reset",
            "system key",
            "mixed keys",
            "foreign attachment",
        ] {
            rt.hit_tests.drag.active = Some(make_press());
            let mut req = control(scope, 101, case != "modifier up");
            let InputCommand::Keyboard { events, .. } = &mut req.command else {
                unreachable!()
            };
            match case {
                "other epoch" => {
                    if let KeyboardEvent::KeyEvent { epoch, .. } = &mut events[0] {
                        *epoch += 1;
                    }
                }
                "reset" => {
                    events[0] = KeyboardEvent::KeyboardReset {
                        epoch: scope.input.keyboard.epoch + 1,
                    }
                }
                "system key" => {
                    if let KeyboardEvent::KeyEvent { system, .. } = &mut events[0] {
                        *system = true;
                    }
                }
                "mixed keys" => {
                    let mut extra = events[0].clone();
                    if let KeyboardEvent::KeyEvent { key, .. } = &mut extra {
                        *key = KeyIdentity {
                            virtual_key: 0x41,
                            scan_code: 0x1e,
                            extended: false,
                        };
                    }
                    events.push(extra);
                }
                "foreign attachment" => req.attachment += 1,
                _ => {}
            }
            rt.record_drag_input(scope.connection, &req, case != "rejected");
            assert_eq!(
                rt.hit_tests.drag.active.as_ref().map(|p| p.query.request),
                matches!(case, "accepted" | "modifier up" | "foreign attachment")
                    .then_some(scope.hit),
                "{case}"
            );
        }
    });
}
