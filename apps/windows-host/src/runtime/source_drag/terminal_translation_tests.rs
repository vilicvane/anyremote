//! Geometry changes are explicit model inputs on real private HWND identities.
//! No native input, foreground operation or move/size loop is performed here.
use super::*;
use anyremote_windows_control::ScreenPoint;

fn press(original: &WindowSnapshot) -> Press {
    Press {
        layout: None,
        identity: GestureIdentity::new(
            Query {
                connection: 7,
                request: RequestId::new(9).unwrap(),
                attachment: 11,
                mapping: 13,
                window: original.id.value(),
                point: [10, 10],
                layout_generation: None,
                presented_landings: false,
                scene: 0,
            },
            RequestId::new(8).unwrap(),
            original.id,
            5,
            17,
            0,
            0,
            0,
            None,
        ),
        original: original.clone(),
        anchor: [original.client.left + 50, original.client.top + 50],
        coord_ref_delta: [0, 0],
        coord_ref_remote: [original.client.left + 50, original.client.top + 50],
        follow_root: true,
        follow_maximized_caption: false,
        observe_resize: false,
        caption_origin: false,
        motion: Motion::Undecided,
        delivery: DeliveryLedger::default(),
    }
}

fn translated(original: &WindowSnapshot, x: i32, y: i32, revision: u64) -> WindowSnapshot {
    let mut current = original.clone();
    current.window = shifted(original.window, [x, y, x, y]);
    current.client = shifted(original.client, [x, y, x, y]);
    current.position_revision += revision;
    current.input_revision += revision;
    current
}

fn submitted(p: &Press, sample: &WindowSnapshot, delta: [i32; 2]) -> Submitted {
    Submitted::applied(
        sample,
        ScreenPoint {
            x: p.anchor[0] + delta[0],
            y: p.anchor[1] + delta[1],
        },
    )
}

fn pending(p: &Press, sent: &Submitted, before_up: WindowSnapshot, now: Instant) -> State {
    let mut delivery = DeliveryLedger::default();
    delivery.record_source(sent.clone());
    let armed = Press {
        layout: None,
        identity: p.identity,
        original: p.original.clone(),
        anchor: p.anchor,
        coord_ref_delta: p.coord_ref_delta,
        coord_ref_remote: p.coord_ref_remote,
        follow_root: p.follow_root,
        follow_maximized_caption: p.follow_maximized_caption,
        observe_resize: p.observe_resize,
        caption_origin: p.caption_origin,
        motion: p.motion,
        delivery,
    };
    let motion = p.motion.observe(&p.original, &before_up, false).unwrap();
    let released = armed
        .released(
            RequestId::new(19).unwrap(),
            before_up,
            motion,
            p.original.hwnd,
            now,
        )
        .unwrap();
    State {
        released: Some(released),
        ..Default::default()
    }
}

fn keys() -> anyremote_input::KeyboardState {
    anyremote_input::KeyboardState {
        epoch: 17,
        synchronized: true,
        pressed: vec![],
    }
}

#[test]
fn caption_presentation_requires_a_captured_translation_along_an_applied_move() {
    samples(|original, other| {
        let mut p = press(&original);
        let step = translated(&original, 10, 5, 1);
        p.caption_origin = true;
        assert!(!p.caption_feedback(&step, original.hwnd, false));
        p.delivery.record_source(submitted(&p, &original, [20, 10]));
        assert!(p.caption_feedback(&step, original.hwnd, false));
        assert!(!p.caption_feedback(&original, original.hwnd, false));
        assert!(!p.caption_feedback(&step, other.hwnd, false));
        assert!(!p.caption_feedback(&translated(&original, -10, 5, 1), original.hwnd, false));
        assert!(!p.caption_feedback(&resized(&original, [0, 0, 20, 0], 1), original.hwnd, false));

        // Native move/size rounding can overshoot a 3px pointer delta by 1px,
        // and work-area clamping can cap the submitted point while the window
        // continues along the requested direction.
        p.delivery.record_source(submitted(&p, &original, [3, 1]));
        assert!(p.caption_feedback(&translated(&original, 4, 1, 1), original.hwnd, false));
        p.delivery.record_source(submitted(&p, &original, [0, 137]));
        assert!(p.caption_feedback(&translated(&original, 0, 200, 1), original.hwnd, false));

        p.caption_origin = false;
        p.delivery.record_source(submitted(&p, &original, [20, 10]));
        assert!(!p.caption_feedback(&step, original.hwnd, false));
        assert!(p.caption_feedback(&step, original.hwnd, true));
        assert!(!p.caption_feedback(&resized(&original, [0, 0, 20, 0], 1), original.hwnd, true));
    });
}

#[test]
fn catalog_recovery_keeps_the_bound_press_or_its_unexpired_terminal_geometry() {
    samples(|original, other| {
        let now = Instant::now();
        let mut state = State::default();
        let p = press(&original);
        state.offered = Some(Offer {
            workspace: None,
            layout_generation: None,
            query: p.identity.query(),
            original: original.clone(),
            anchor: p.anchor,
            caption_child: None,
        });
        assert!(state.observation_binding(now).is_none());

        state.active = Some(p);
        let (identity, source, held) = state.observation_binding(now).unwrap();
        assert_eq!(identity.root(), original.id);
        assert_eq!(source.id, original.id);
        assert_eq!(identity.epoch(), 17);
        assert!(held);

        // The real final MOVE can have been accepted while the native outer
        // rectangle is still one step short at UP.
        let p = state.active.take().unwrap();
        let measured = translated(&original, 40, 20, 1);
        let end = translated(&original, 44, 22, 2);
        let sent = submitted(&p, &measured, [44, 22]);
        let mut state = pending(&p, &sent, measured.clone(), now);
        let (identity, retained, held) = state.observation_binding(now).unwrap();
        assert_eq!(identity.hit(), p.identity.hit());
        assert_eq!(retained.window, measured.window);
        assert_eq!(identity.epoch(), p.identity.epoch());
        assert!(!held);
        assert!(resize::same_frame(retained, &end));
        assert!(!resize::same_frame(retained, &other));
        let mut unfocused = end.clone();
        unfocused.foreground = false;
        assert!(!resize::same_frame(retained, &unfocused));
        assert!(
            state
                .observation_binding(now + Released::LIFETIME + Duration::from_millis(1))
                .is_none()
        );

        let frame = crate::window_stream::geometry(&end, [0, 0]);
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        assert!(state.observation_binding(now).is_none());
    });
}

#[test]
fn directory_and_picture_share_one_native_trajectory_but_only_the_picture_spends_its_receipt() {
    samples(|original, _| {
        let now = Instant::now();
        let p = press(&original);
        let sent = submitted(&p, &original, [44, 22]);
        let end = translated(&original, 44, 22, 2);
        let observe = |state: &mut State, point: &WindowSnapshot, consumer| {
            let frame = crate::window_stream::geometry(point, [0, 0]);
            state.released_tags(point, &frame, now, &keys(), false, consumer)
        };
        let mut state = pending(&p, &sent, original.clone(), now);
        assert_eq!(
            observe(&mut state, &original, PlacementConsumer::Directory),
            None
        );
        let expected = Some((Some(p.identity.hit()), None));
        assert_eq!(
            observe(&mut state, &end, PlacementConsumer::Directory),
            expected
        );
        assert_eq!(
            observe(&mut state, &end, PlacementConsumer::Picture),
            expected
        );
        assert_eq!(observe(&mut state, &end, PlacementConsumer::Picture), None);

        let mut state = pending(&p, &sent, original.clone(), now);
        let overshoot = translated(&original, 60, 22, 1);
        assert_eq!(
            observe(&mut state, &overshoot, PlacementConsumer::Directory),
            None
        );
        assert_eq!(observe(&mut state, &end, PlacementConsumer::Picture), None);
    });
}

#[test]
fn fast_up_before_first_translation_waits_for_the_applied_endpoint_frame() {
    samples(|original, _| {
        let now = Instant::now();
        let p = press(&original);
        let sent = submitted(&p, &original, [44, 22]);
        let mut state = pending(&p, &sent, original.clone(), now);
        let old_frame = crate::window_stream::geometry(&original, [0, 0]);
        for elapsed in [0, 1, 2] {
            assert_eq!(
                state.take_released_tags(
                    &original,
                    &old_frame,
                    now + Duration::from_millis(elapsed),
                    &keys(),
                    false
                ),
                None
            );
            assert_eq!(state.released.as_ref().unwrap().at, now);
        }
        let end = translated(&original, 44, 22, 1);
        assert_eq!(
            state.take_released_tags(&end, &old_frame, now, &keys(), false),
            None
        );
        assert!(
            state.released.is_some(),
            "old queued frame consumed final native evidence"
        );
        let frame = crate::window_stream::geometry(&end, [0, 0]);
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            None
        );
    });
}

#[test]
fn confirmed_root_loop_without_capture_at_up_tags_only_its_endpoint_frame() {
    samples(|original, other| {
        let now = Instant::now();
        let mut p = press(&original);
        p.delivery.record_source(submitted(&p, &original, [44, 22]));
        let up = RequestId::new(114).unwrap();
        // The source thread reported INMOVESIZE and this exact root, while
        // USER32 momentarily reported no capture before the actual button UP.
        // A different capture recipient cannot provide this terminal proof.
        assert!(
            p.released(up, original.clone(), Motion::Undecided, other.hwnd, now)
                .is_none()
        );
        let mut state = State {
            released: p.released(
                up,
                original.clone(),
                Motion::Undecided,
                HWND::default(),
                now,
            ),
            ..Default::default()
        };
        let start_frame = crate::window_stream::geometry(&original, [0, 0]);
        assert_eq!(
            state.take_released_tags(&original, &start_frame, now, &keys(), false),
            None
        );
        let end = translated(&original, 44, 22, 1);
        assert_eq!(
            state.take_released_tags(&end, &start_frame, now, &keys(), false),
            None
        );
        let frame = crate::window_stream::geometry(&end, [0, 0]);
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            None
        );
    });
}

#[test]
fn halfway_measurement_does_not_spend_the_distinct_strict_endpoint() {
    samples(|original, _| {
        let now = Instant::now();
        let mut p = press(&original);
        p.motion = Motion::Translating;
        let last_read = translated(&original, 7, 3, 1);
        let sent = submitted(&p, &last_read, [44, 22]);
        let at_up = translated(&original, 20, 10, 2);
        let mut state = pending(&p, &sent, at_up.clone(), now);
        for (sample, expected) in [
            (at_up, Some((Some(p.identity.hit()), None))),
            (translated(&original, 30, 16, 3), None),
        ] {
            let frame = crate::window_stream::geometry(&sample, [0, 0]);
            assert_eq!(
                state.take_released_tags(&sample, &frame, now, &keys(), false),
                expected
            );
            assert!(state.released.is_some());
        }
        let end = translated(&original, 44, 22, 4);
        let frame = crate::window_stream::geometry(&end, [0, 0]);
        assert_eq!(
            state.take_released_tags(&end, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
    });
}

#[test]
fn final_endpoint_rejects_external_geometry_aba_and_frame_authority_changes() {
    samples(|original, other| {
        let now = Instant::now();
        let p = press(&original);
        let sent = submitted(&p, &original, [44, 22]);
        let end = translated(&original, 44, 22, 1);
        let mut variants = vec![
            other,
            translated(&original, 45, 22, 1),
            translated(&original, -1, 0, 1),
        ];
        let mut changed = original.clone();
        changed.position_revision += 1;
        variants.push(changed);
        let mut changed = end.clone();
        changed.owner = Some(HWND(123usize as *mut _));
        variants.push(changed);
        let mut changed = end.clone();
        changed.foreground = false;
        variants.push(changed);
        let mut changed = end.clone();
        changed.layout_revision += 1;
        variants.push(changed);
        let mut changed = end.clone();
        changed.dpi += 48;
        variants.push(changed);
        let mut changed = end.clone();
        changed.client.left += 1;
        variants.push(changed);
        for changed in variants {
            let mut state = pending(&p, &sent, original.clone(), now);
            let frame = crate::window_stream::geometry(&changed, [0, 0]);
            assert_eq!(
                state.take_released_tags(&changed, &frame, now, &keys(), false),
                None
            );
            assert!(
                state.released.is_none(),
                "invalid scope/geometry retained endpoint"
            );
            let frame = crate::window_stream::geometry(&end, [0, 0]);
            assert_eq!(
                state.take_released_tags(&end, &frame, now, &keys(), false),
                None,
                "later return re-armed it"
            );
        }
        let mut state = pending(&p, &sent, original.clone(), now);
        let half = translated(&original, 20, 10, 1);
        let frame = crate::window_stream::geometry(&half, [0, 0]);
        assert_eq!(
            state.take_released_tags(&half, &frame, now, &keys(), false),
            None
        );
        let mut aba = half;
        aba.position_revision += 2;
        assert_eq!(
            state.take_released_tags(&aba, &frame, now, &keys(), false),
            None
        );
        assert!(state.released.is_none());
    });
}

#[test]
fn one_move_clamped_to_the_top_edge_follows_only_the_observed_21_pixel_translation() {
    samples(|original, _| {
        let now = Instant::now();
        let mut p = press(&original);
        p.anchor[1] = original.client.top + 21;
        let sent = Submitted::applied(
            &original,
            ScreenPoint {
                x: p.anchor[0] - 44,
                y: original.client.top,
            },
        );
        for (delta_y, accepted) in [(-21, true), (-22, false)] {
            let mut state = pending(&p, &sent, original.clone(), now);
            let end = translated(&original, -44, delta_y, 1);
            let frame = crate::window_stream::geometry(&end, [0, 0]);
            assert_eq!(
                state.take_released_tags(&end, &frame, now, &keys(), false),
                accepted.then_some((Some(p.identity.hit()), None))
            );
        }
    });
}

#[test]
fn terminal_translation_uses_the_submitted_screen_point_and_original_press_lifetime() {
    samples(|original, other| {
        let now = Instant::now();
        let p = press(&original);
        for point in [
            ScreenPoint {
                x: original.client.left - 1,
                y: p.anchor[1],
            },
            ScreenPoint {
                x: original.client.right,
                y: p.anchor[1],
            },
            // The pointer requested a pixel above the client. Windows was
            // actually sent its top edge, as in the one-sample Terminal drag.
            ScreenPoint {
                x: p.anchor[0] - 44,
                y: original.client.top,
            },
        ] {
            let exact = Submitted::applied(&original, point);
            let mut state = pending(&p, &exact, original.clone(), now);
            let end = translated(&original, point.x - p.anchor[0], point.y - p.anchor[1], 1);
            let frame = crate::window_stream::geometry(&end, [0, 0]);
            assert_eq!(
                state.take_released_tags(&end, &frame, now, &keys(), false),
                Some((Some(p.identity.hit()), None))
            );
        }
        let sent = submitted(&p, &original, [44, 22]);
        // A fresh press owns no previous press's successful motion. Neither a
        // client point nor root capture by itself can create a terminal proof.
        assert!(
            p.released(
                RequestId::new(19).unwrap(),
                original.clone(),
                Motion::Undecided,
                original.hwnd,
                now
            )
            .is_none()
        );
        let mut armed = press(&original);
        armed.delivery.record_source(sent.clone());
        assert!(
            armed
                .released(
                    RequestId::new(19).unwrap(),
                    original.clone(),
                    Motion::Undecided,
                    other.hwnd,
                    now
                )
                .is_none()
        );
        let mut aba = original.clone();
        aba.position_revision += 2;
        assert!(
            armed
                .released(
                    RequestId::new(19).unwrap(),
                    aba,
                    Motion::Translating,
                    original.hwnd,
                    now
                )
                .is_none()
        );
        let end = translated(&original, 44, 22, 1);
        let frame = crate::window_stream::geometry(&end, [0, 0]);
        for (epoch, synchronized, left, age) in [
            (18, true, false, 0),
            (17, false, false, 0),
            (17, true, true, 0),
            (17, true, false, 1001),
        ] {
            let mut state = pending(&p, &sent, original.clone(), now);
            let keys = anyremote_input::KeyboardState {
                epoch,
                synchronized,
                pressed: vec![],
            };
            assert_eq!(
                state.take_released_tags(
                    &end,
                    &frame,
                    now + Duration::from_millis(age),
                    &keys,
                    left
                ),
                None
            );
            assert!(state.released.is_none());
        }
    });
}

#[test]
fn native_limit_measured_before_up_still_tags_once_without_reaching_requested_endpoint() {
    samples(|original, _| {
        let now = Instant::now();
        let mut p = press(&original);
        p.motion = Motion::Translating;
        let earlier = translated(&original, 7, 3, 1);
        let sent = submitted(&p, &earlier, [44, 22]);
        let limited = translated(&original, 32, 16, 2);
        let frame = crate::window_stream::geometry(&limited, [0, 0]);
        let mut state = pending(&p, &sent, limited.clone(), now);
        assert_eq!(
            state.take_released_tags(&limited, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        assert!(
            state.released.is_some(),
            "measured frame spent a different endpoint"
        );
        assert_eq!(
            state.take_released_tags(&limited, &frame, now, &keys(), false),
            None
        );
        assert_eq!(
            state.take_released_tags(
                &limited,
                &frame,
                now + Duration::from_millis(1001),
                &keys(),
                false
            ),
            None
        );
        assert!(state.released.is_none());
    });
}

#[test]
fn reverse_translation_can_return_to_origin_but_not_overshoot_or_reenter() {
    samples(|original, _| {
        let now = Instant::now();
        let mut p = press(&original);
        p.motion = Motion::Translating;
        let earlier = translated(&original, 44, 22, 1);
        let sent = submitted(&p, &earlier, [0, 0]);
        let at_up = translated(&original, 20, 10, 2);
        let mut state = pending(&p, &sent, at_up.clone(), now);
        let frame = crate::window_stream::geometry(&at_up, [0, 0]);
        assert_eq!(
            state.take_released_tags(&at_up, &frame, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        let end = translated(&original, 0, 0, 3);
        let endframe = crate::window_stream::geometry(&end, [0, 0]);
        assert_eq!(
            state.take_released_tags(&end, &endframe, now, &keys(), false),
            Some((Some(p.identity.hit()), None))
        );
        let mut state = pending(&p, &sent, at_up, now);
        let overshot = translated(&original, -1, 0, 3);
        let frame = crate::window_stream::geometry(&overshot, [0, 0]);
        assert_eq!(
            state.take_released_tags(&overshot, &frame, now, &keys(), false),
            None
        );
        assert!(state.released.is_none());
        assert_eq!(
            state.take_released_tags(&end, &endframe, now, &keys(), false),
            None
        );
    });
}

#[test]
fn terminal_receipt_obeys_existing_failed_up_new_press_and_hit_invalidation() {
    samples(|original, _| {
        let now = Instant::now();
        let p = press(&original);
        let sent = submitted(&p, &original, [44, 22]);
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
        let mut state = pending(&p, &sent, original.clone(), now);
        state.record_released_input(99, &up, false, None);
        assert!(
            state.released.is_some(),
            "foreign request cannot cancel this receipt"
        );
        state.record_released_input(7, &up, true, Some((&keys(), false)));
        assert!(state.released.is_some());
        state.record_released_input(7, &up, false, Some((&keys(), false)));
        assert!(state.released.is_none(), "failed real UP");
        let mut down = up;
        down.id = RequestId::new(20).unwrap();
        if let InputCommand::Button { down, .. } = &mut down.command {
            *down = true;
        }
        let mut state = pending(&p, &sent, original.clone(), now);
        state.record_released_input(7, &down, true, Some((&keys(), true)));
        assert!(state.released.is_none(), "next press");
        let mut state = pending(&p, &sent, original, now);
        state.clear_released();
        assert!(state.released.is_none(), "retired input scope");
    });
}
