use anyremote_session::{
    ActivationOutcome, Button, CleanupResult, ControlRequest, ErrorCode, Failure, Geometry,
    InputOutcome, InputSnapshot, KeyboardState, RequestId, RetirementReason, ServerEvent,
    WindowInfo,
};

fn request() -> RequestId {
    RequestId::new(19).unwrap()
}

#[test]
fn display_catalog_and_attachment_keep_window_and_desktop_namespaces_distinct() {
    use anyremote_session::{Attachment, DisplayInfo, ViewInfo, ViewTarget};
    let display = DisplayInfo {
        display_id: 8,
        name: "Fixture display".into(),
        revision: 1,
        bounds: [-100, 0, 0, 100],
        dpi: 96,
        primary: false,
    };
    let mut attached = ServerEvent::Attached {
        request_id: request(),
        attachment: Attachment {
            id: 1,
            connection_id: 2,
            target: ViewTarget::Desktop { display_id: 8 },
        },
        view: ViewInfo::Desktop(display.clone()),
    };
    attached.validate().unwrap();
    let ServerEvent::Attached { view, .. } = &mut attached else {
        unreachable!()
    };
    *view = ViewInfo::Window(window(true));
    assert!(attached.validate().is_err());
    assert!(
        ServerEvent::DisplaysChanged {
            displays: vec![display.clone(), display]
        }
        .validate()
        .is_err()
    );
}

fn failure(code: ErrorCode) -> Failure {
    Failure {
        code,
        message: "test diagnostic".into(),
    }
}

fn window(foreground: bool) -> WindowInfo {
    WindowInfo {
        window_id: 8,
        app_id: 1,
        role: anyremote_session::WindowRole::Independent,
        parent_window_id: None,
        title: "source".into(),
        process_id: 20,
        dpi: 144,
        monitor_dpi: 192,
        geometry: Geometry {
            position_revision: 2,
            layout_revision: 4,
            input_revision: 13,
            window: [-100, 20, 540, 500],
            client: [-98, 50, 538, 498],
            capture_origin: [-100, 20],
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground,
    }
}

fn roundtrip(event: &ServerEvent) -> anyhow::Result<ServerEvent> {
    event.validate()?;
    let decoded = serde_json::from_slice::<ServerEvent>(&serde_json::to_vec(event)?)?;
    decoded.validate()?;
    assert_eq!(&decoded, event);
    Ok(decoded)
}

#[test]
fn viewport_distinguishes_requested_display_scale_from_observed_legacy_window_dpi() {
    use anyremote_session::{Command, WindowViewportMode};
    let set = |attachment, size, dpi| ControlRequest {
        id: request(),
        command: Command::SetWindowViewport {
            attachment,
            size,
            dpi,
        },
    };
    set(7, [800, 500], 192).validate().unwrap();
    assert!(set(0, [800, 500], 96).validate().is_err());
    assert!(set(7, [63, 500], 96).validate().is_err());
    assert!(set(7, [800, 8193], 96).validate().is_err());
    assert!(set(7, [800, 500], 0).validate().is_err());
    assert!(set(7, [800, 500], 65536).validate().is_err());
    let reply = |mode, window_dpi, monitor_dpi, min_mapping_id| ServerEvent::WindowViewport {
        request_id: request(),
        attachment: 7,
        size: [760, 500], // source application constrained the requested width
        mode,
        window_dpi,
        monitor_dpi,
        min_mapping_id,
    };
    for mode in [
        WindowViewportMode::Adapted,
        WindowViewportMode::Preserved,
        WindowViewportMode::Adjusted,
    ] {
        let result = roundtrip(&reply(mode, 96, 192, 4)).unwrap();
        assert_eq!(result.request_id(), Some(request()));
    }
    assert!(
        reply(WindowViewportMode::Adapted, 96, 192, 0)
            .validate()
            .is_err()
    );
    assert!(
        reply(WindowViewportMode::Preserved, 0, 192, 4)
            .validate()
            .is_err()
    );
    assert!(
        reply(WindowViewportMode::Preserved, 96, 0, 4)
            .validate()
            .is_err()
    );
}

#[test]
fn native_hit_replies_echo_the_presented_target_and_validate_image_coordinates() {
    use anyremote_session::{Command, WindowHit};
    let lookup = |point| ControlRequest {
        id: request(),
        command: Command::WindowHitTest {
            attachment: 9,
            mapping_id: 4,
            window_id: 8,
            point,
        },
    };
    lookup([0, 16383]).validate().unwrap();
    assert!(lookup([-1, 10]).validate().is_err());
    assert!(lookup([16384, 0]).validate().is_err());
    let reply = ServerEvent::WindowHitTest {
        request_id: request(),
        attachment: 9,
        mapping_id: 4,
        window_id: 8,
        point: [25, 30],
        hit: WindowHit::Caption,
    };
    assert_eq!(roundtrip(&reply).unwrap().request_id(), Some(request()));
    let mut source = window(true);
    source.dpi = 0;
    assert!(source.validate().is_err());
    source.dpi = 96;
    source.monitor_dpi = 0;
    assert!(source.validate().is_err());
}

#[test]
fn catalog_lifetimes_and_roles_are_explicit_pushes() -> anyhow::Result<()> {
    let mut popup = window(true);
    popup.role = anyremote_session::WindowRole::Menu;
    popup.parent_window_id = Some(7);
    let opened = ServerEvent::WindowOpened {
        window: popup.clone(),
    };
    assert_eq!(roundtrip(&opened)?.request_id(), None);
    assert_eq!(
        roundtrip(&ServerEvent::AppClosed {
            app_id: popup.app_id
        })?
        .request_id(),
        None
    );
    popup.parent_window_id = Some(popup.window_id);
    assert!(popup.validate().is_err());
    popup.parent_window_id = None;
    popup.app_id = 0;
    assert!(popup.validate().is_err());
    Ok(())
}

#[test]
fn request_correlation_never_accepts_the_push_sentinel() -> anyhow::Result<()> {
    assert!(RequestId::new(0).is_none());
    assert!(serde_json::from_str::<RequestId>("0").is_err());
    assert!(serde_json::from_str::<ControlRequest>(r#"{"id":0,"command":"Status"}"#).is_err());
    let id = RequestId::new(u64::MAX).unwrap();
    assert_eq!(serde_json::to_string(&id)?, u64::MAX.to_string());
    assert_eq!(serde_json::from_str::<RequestId>(&id.to_string())?, id);
    let reply = ServerEvent::Detached {
        request_id: request(),
        attachment: 42,
        cleanup: CleanupResult::Complete,
    };
    let mut wire = serde_json::to_value(reply)?;
    wire["Detached"]["request_id"] = 0.into();
    assert!(serde_json::from_value::<ServerEvent>(wire).is_err());
    Ok(())
}

#[test]
fn activation_denial_carries_its_own_observation_without_a_push() -> anyhow::Result<()> {
    let event = ServerEvent::Activation {
        request_id: request(),
        attachment: 42,
        outcome: ActivationOutcome::NotForeground,
        window: window(false),
    };
    assert_eq!(roundtrip(&event)?.request_id(), Some(request()));
    let mut contradicted = event;
    if let ServerEvent::Activation { outcome, .. } = &mut contradicted {
        *outcome = ActivationOutcome::Foreground;
    }
    assert!(contradicted.validate().is_err());
    Ok(())
}

#[test]
fn rejected_input_distinguishes_preserved_ownership_from_missing_attachment() -> anyhow::Result<()>
{
    let preserved = InputSnapshot {
        keyboard: KeyboardState {
            epoch: 8,
            synchronized: true,
            pressed: Vec::new(),
        },
        buttons: vec![Button::Left],
    };
    let event = ServerEvent::InputResult {
        request_id: request(),
        attachment: 42,
        sequence: Some(5),
        outcome: InputOutcome::Rejected {
            error: failure(ErrorCode::StaleGeometry),
        },
        state: Some(preserved),
        cleanup: None,
    };
    roundtrip(&event)?;
    roundtrip(&ServerEvent::InputResult {
        request_id: request(),
        attachment: 900,
        sequence: None,
        outcome: InputOutcome::Rejected {
            error: failure(ErrorCode::StaleAttachment),
        },
        state: None,
        cleanup: None,
    })?;
    Ok(())
}

#[test]
fn accepted_input_requires_post_state_and_complete_cleanup_cannot_keep_buttons() {
    let mut event = ServerEvent::InputResult {
        request_id: request(),
        attachment: 42,
        sequence: None,
        outcome: InputOutcome::Accepted,
        state: None,
        cleanup: None,
    };
    assert!(event.validate().is_err());
    if let ServerEvent::InputResult { state, cleanup, .. } = &mut event {
        *state = Some(InputSnapshot {
            buttons: vec![Button::Left],
            ..Default::default()
        });
        *cleanup = Some(CleanupResult::Complete);
    }
    assert!(event.validate().is_err());
    if let ServerEvent::InputResult { state, .. } = &mut event {
        *state = Some(InputSnapshot::default());
    }
    event.validate().unwrap();
    if let ServerEvent::InputResult { cleanup, .. } = &mut event {
        *cleanup = Some(CleanupResult::Pending {
            error: failure(ErrorCode::CleanupPending),
        });
    }
    assert!(event.validate().is_err());
}

#[test]
fn asynchronous_cleanup_and_retirement_cannot_acknowledge_a_request() -> anyhow::Result<()> {
    let cleanup = CleanupResult::Pending {
        error: failure(ErrorCode::CleanupPending),
    };
    let state = ServerEvent::InputState {
        resume_after_mapping: None,
        attachment: 42,
        state: InputSnapshot {
            keyboard: KeyboardState {
                epoch: 8,
                ..Default::default()
            },
            buttons: vec![Button::Left],
        },
        cleanup: Some(cleanup.clone()),
    };
    assert_eq!(roundtrip(&state)?.request_id(), None);
    let retired = ServerEvent::AttachmentRetired {
        attachment: 42,
        reason: RetirementReason::SourceClosed,
        cleanup: cleanup.clone(),
    };
    assert_eq!(roundtrip(&retired)?.request_id(), None);
    assert_eq!(
        roundtrip(&ServerEvent::Detached {
            request_id: request(),
            attachment: 42,
            cleanup,
        })?
        .request_id(),
        Some(request())
    );
    Ok(())
}

#[test]
fn automatic_resume_barrier_requires_confirmed_cleanup_and_allows_no_prior_frame()
-> anyhow::Result<()> {
    let mut event = ServerEvent::InputState {
        attachment: 42,
        state: InputSnapshot::default(),
        cleanup: Some(CleanupResult::Complete),
        resume_after_mapping: Some(0),
    };
    roundtrip(&event)?;
    if let ServerEvent::InputState { cleanup, .. } = &mut event {
        *cleanup = Some(CleanupResult::Pending {
            error: failure(ErrorCode::CleanupPending),
        });
    }
    assert!(event.validate().is_err());
    if let ServerEvent::InputState { cleanup, .. } = &mut event {
        *cleanup = None;
    }
    assert!(event.validate().is_err());
    Ok(())
}

#[test]
fn input_state_rejects_duplicate_ownership_and_invalid_synchronization() {
    let mut state = InputSnapshot {
        buttons: vec![Button::Left, Button::Left],
        ..Default::default()
    };
    assert!(state.validate().is_err());
    state.buttons.clear();
    state.keyboard.synchronized = true;
    assert!(state.validate().is_err());
}
