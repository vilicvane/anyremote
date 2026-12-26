use anyremote_session::{
    Button, Command, ControlRequest, InputCommand, InputRequest, KeyboardEvent, LeaseState,
    RequestId, SessionState,
};

#[test]
fn disconnected_view_cannot_reenter_and_cleanup_blocks_takeover() -> anyhow::Result<()> {
    let mut session = SessionState::new(9)?;
    let old = session.connect("authenticated certificate A".into())?;
    let view = session.attach(
        old,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 88,
        },
    )?;
    session.claim_control(old, view.id)?;
    assert_eq!(session.disconnect(old), Some(view.id));
    assert!(session.attachment(old, view.id).is_err());
    let fresh = session.connect("authenticated certificate A".into())?;
    let next = session.attach(
        fresh,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 88,
        },
    )?;
    assert_eq!(view.target, next.target);
    assert_ne!(old, fresh);
    assert_ne!(view.id, next.id);
    assert!(session.claim_control(fresh, next.id).is_err());
    assert!(session.confirm_released(next.id).is_err());
    session.confirm_released(view.id)?;
    session.claim_control(fresh, next.id)?;
    assert!(session.require_control(fresh, view.id).is_err());
    session.require_control(fresh, next.id)?;
    assert_eq!(session.snapshot().session_id, 9);
    Ok(())
}

#[test]
fn detached_cleanup_survives_disconnect_and_cannot_release_new_owner() -> anyhow::Result<()> {
    let mut session = SessionState::new(1)?;
    let first = session.connect("A".into())?;
    let second = session.connect("B".into())?;
    let view = session.attach(
        first,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 1,
        },
    )?;
    let other = session.attach(
        second,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    )?;
    session.claim_control(first, view.id)?;
    assert!(session.attachment(second, view.id).is_err());
    assert!(session.detach(first, view.id)?);
    assert_eq!(session.disconnect(first), Some(view.id));
    assert_eq!(
        session.snapshot().lease,
        LeaseState::Releasing {
            attachment: view.id
        }
    );
    assert!(session.claim_control(second, other.id).is_err());
    session.confirm_released(view.id)?;
    session.select(second, other.id)?;
    session.claim_control(second, other.id)?;
    assert!(session.confirm_released(view.id).is_err());
    session.require_control(second, other.id)?;
    Ok(())
}

#[test]
fn switching_views_requires_release_confirmation() -> anyhow::Result<()> {
    let mut session = SessionState::new(1)?;
    let connection = session.connect("A".into())?;
    let a = session.attach(
        connection,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 1,
        },
    )?;
    let b = session.attach(
        connection,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    )?;
    session.claim_control(connection, a.id)?;
    assert!(session.claim_control(connection, b.id).is_err());
    session.begin_release(a.id)?;
    assert!(session.require_control(connection, a.id).is_err());
    assert!(session.claim_control(connection, b.id).is_err());
    session.confirm_released(a.id)?;
    session.select(connection, b.id)?;
    session.claim_control(connection, b.id)?;
    assert_eq!(session.snapshot().attachments.len(), 2);
    Ok(())
}

#[test]
fn selection_cannot_steal_another_connection_or_implicitly_follow_detach() -> anyhow::Result<()> {
    use anyremote_session::ViewTarget;
    let mut session = SessionState::new(1)?;
    let first = session.connect("A".into())?;
    let second = session.connect("B".into())?;
    let a = session.attach(
        first,
        ViewTarget::Window {
            app_id: 1,
            window_id: 1,
        },
    )?;
    let b = session.attach(
        second,
        ViewTarget::Window {
            app_id: 2,
            window_id: 2,
        },
    )?;
    assert_eq!(session.snapshot().selected_attachment, Some(a.id));
    assert!(session.select(second, b.id).is_err());
    assert!(session.claim_control(second, b.id).is_err());
    session.detach(first, a.id)?;
    assert_eq!(session.snapshot().selected_attachment, None);
    let c = session.attach(
        first,
        ViewTarget::Window {
            app_id: 3,
            window_id: 3,
        },
    )?;
    assert_eq!(session.snapshot().selected_attachment, None);
    session.select(second, b.id)?;
    assert!(session.select(first, c.id).is_err());
    session.disconnect(second);
    assert_eq!(session.snapshot().selected_attachment, None);
    session.select(first, c.id)?;
    Ok(())
}

#[test]
fn wire_keeps_full_raw_repeat_and_rejects_invalid_transitions() -> anyhow::Result<()> {
    let native = anyremote_input::KeyboardEvent::KeyEvent {
        epoch: 1,
        key: anyremote_input::KeyIdentity {
            virtual_key: 0x41,
            scan_code: 0x1e,
            extended: false,
        },
        down: true,
        repeat: true,
        repeat_count: u16::MAX,
        system: true,
    };
    let wire: KeyboardEvent = native.clone().into();
    assert_eq!(anyremote_input::KeyboardEvent::from(wire.clone()), native);
    let mut request = InputRequest {
        gesture: None,
        observe_root_drag: None,
        observe_root_resize: false,
        id: RequestId::new(1).unwrap(),
        attachment: 1,
        command: InputCommand::Keyboard {
            sequence: 1,
            events: vec![wire],
        },
    };
    request.validate()?;
    if let InputCommand::Keyboard { events, .. } = &mut request.command
        && let KeyboardEvent::KeyEvent { down, .. } = &mut events[0]
    {
        *down = false;
    }
    assert!(request.validate().is_err());
    assert!(
        ControlRequest {
            id: RequestId::new(1).unwrap(),
            command: Command::Resize {
                attachment: 1,
                size: [0, 400]
            }
        }
        .validate()
        .is_err()
    );
    Ok(())
}

#[test]
fn begin_click_preserves_reset_identity_and_the_actual_button() -> anyhow::Result<()> {
    let request = InputRequest {
        gesture: None,
        observe_root_drag: None,
        observe_root_resize: false,
        id: RequestId::new(91).unwrap(),
        attachment: 42,
        command: InputCommand::BeginClick {
            sequence: 33,
            epoch: 7,
            mapping_id: 19,
            point: [-120, 456],
            button: Button::X2,
        },
    };
    request.validate()?;
    let wire = serde_json::to_vec(&request)?;
    let decoded: InputRequest = serde_json::from_slice(&wire)?;
    assert_eq!(decoded, request);
    decoded.validate()?;

    for zero in 0..4 {
        let mut invalid = decoded.clone();
        let InputCommand::BeginClick {
            sequence,
            epoch,
            mapping_id,
            ..
        } = &mut invalid.command
        else {
            unreachable!()
        };
        match zero {
            0 => invalid.attachment = 0,
            1 => *sequence = 0,
            2 => *epoch = 0,
            3 => *mapping_id = 0,
            _ => unreachable!(),
        }
        assert!(invalid.validate().is_err());
    }
    Ok(())
}

#[test]
fn detach_retaining_gesture_retires_view_while_holding_control_lease() -> anyhow::Result<()> {
    let mut session = SessionState::new(3)?;
    let conn_a = session.connect("A".into())?;
    let conn_b = session.connect("B".into())?;
    let origin = session.attach(
        conn_a,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 10,
        },
    )?;
    let target = session.attach(
        conn_a,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 11,
        },
    )?;
    let other = session.attach(
        conn_b,
        anyremote_session::ViewTarget::Window {
            app_id: 2,
            window_id: 12,
        },
    )?;
    session.claim_control(conn_a, origin.id)?;

    // Detach the closing drag-origin attachment while retaining its active
    // control lease for the in-flight cross-window drag gesture.
    session.detach_retaining_gesture(conn_a, origin.id)?;
    assert!(session.attachment(conn_a, origin.id).is_err());
    assert_eq!(session.snapshot().selected_attachment, None);
    assert_eq!(
        session.snapshot().lease,
        LeaseState::Held {
            attachment: origin.id
        }
    );

    // The owning connection retains gesture control, while other connections
    // and non-origin attachments are blocked until the gesture completes.
    session.require_gesture_control(conn_a, origin.id)?;
    assert!(session.require_gesture_control(conn_b, origin.id).is_err());
    assert!(session.require_control(conn_a, origin.id).is_err());
    assert!(session.select(conn_a, target.id).is_err());
    assert!(session.select(conn_b, other.id).is_err());

    // Once the gesture finishes (UP or release), the lease returns to Available
    // and the surviving sibling window can be selected immediately.
    session.begin_release(origin.id)?;
    session.confirm_released(origin.id)?;
    assert!(session.require_gesture_control(conn_a, origin.id).is_err());
    session.select(conn_a, target.id)?;
    session.claim_control(conn_a, target.id)?;
    Ok(())
}

#[test]
fn attach_does_not_auto_select_while_retained_gesture_holds_lease() -> anyhow::Result<()> {
    let mut session = SessionState::new(4)?;
    let conn = session.connect("A".into())?;
    let origin = session.attach(
        conn,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 10,
        },
    )?;
    session.claim_control(conn, origin.id)?;
    session.detach_retaining_gesture(conn, origin.id)?;
    assert!(session.snapshot().attachments.is_empty());
    assert_eq!(session.snapshot().selected_attachment, None);

    // Re-tearing out into a brand-new window while the retained gesture still
    // holds the session lease must attach passively without auto-selecting it.
    let sibling = session.attach(
        conn,
        anyremote_session::ViewTarget::Window {
            app_id: 1,
            window_id: 20,
        },
    )?;
    assert_eq!(session.snapshot().selected_attachment, None);
    assert_eq!(
        session.snapshot().lease,
        LeaseState::Held {
            attachment: origin.id
        }
    );

    session.begin_release(origin.id)?;
    session.confirm_released(origin.id)?;
    session.select(conn, sibling.id)?;
    assert_eq!(session.snapshot().selected_attachment, Some(sibling.id));
    Ok(())
}
