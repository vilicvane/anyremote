use anyremote_session::{
    ActivationOutcome, Button, CleanupResult, Command, ControlRequest, ErrorCode, Failure,
    Geometry, InputOutcome, InputSnapshot, KeyboardState, MediaControlAction, RequestId,
    RetirementReason, ServerEvent, WindowInfo, WindowMediaControls,
};

fn request() -> RequestId {
    RequestId::new(19).unwrap()
}

#[test]
fn view_selection_is_correlated_but_failed_selection_is_an_authoritative_push() -> anyhow::Result<()>
{
    use anyremote_session::{Command, SessionState, ViewTarget};
    let select = ControlRequest {
        id: request(),
        command: Command::SelectView { attachment: 42 },
    };
    select.validate()?;
    let wire = serde_json::to_vec(&select)?;
    assert_eq!(serde_json::from_slice::<ControlRequest>(&wire)?, select);
    assert!(
        ControlRequest {
            id: request(),
            command: Command::SelectView { attachment: 0 },
        }
        .validate()
        .is_err()
    );
    assert_eq!(
        roundtrip(&ServerEvent::ViewSelected {
            request_id: request(),
            attachment: 42,
        })?
        .request_id(),
        Some(request())
    );
    for selected_attachment in [None, Some(42)] {
        assert_eq!(
            roundtrip(&ServerEvent::ViewSelectionChanged {
                selected_attachment,
            })?
            .request_id(),
            None
        );
    }
    assert!(
        ServerEvent::ViewSelectionChanged {
            selected_attachment: Some(0),
        }
        .validate()
        .is_err()
    );
    let mut state = SessionState::new(1)?;
    let connection = state.connect("selection fixture".into())?;
    state.attach(
        connection,
        ViewTarget::Window {
            app_id: 1,
            window_id: 2,
        },
    )?;
    let mut status = state.snapshot();
    roundtrip(&ServerEvent::Status {
        request_id: request(),
        status: status.clone(),
    })?;
    status.selected_attachment = Some(42);
    assert!(
        ServerEvent::Status {
            request_id: request(),
            status
        }
        .validate()
        .is_err()
    );
    Ok(())
}

#[test]
fn full_catalog_thumbnail_fits_one_control_message_without_logging_pixels() {
    use anyremote_session::{
        MAX_THUMBNAIL_HEIGHT, MAX_THUMBNAIL_PNG_BYTES, MAX_THUMBNAIL_WIDTH, WindowAsset, WindowPng,
        transport::MAX_MESSAGE_BYTES,
    };
    let mut png = vec![0xab; MAX_THUMBNAIL_PNG_BYTES];
    png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    png[8..16].copy_from_slice(b"\x00\x00\x00\x0dIHDR");
    png[16..20].copy_from_slice(&MAX_THUMBNAIL_WIDTH.to_be_bytes());
    png[20..24].copy_from_slice(&MAX_THUMBNAIL_HEIGHT.to_be_bytes());
    let event = ServerEvent::WindowAsset {
        request_id: request(),
        window_id: 7,
        asset: WindowAsset::Thumbnail(WindowPng {
            width: MAX_THUMBNAIL_WIDTH,
            height: MAX_THUMBNAIL_HEIGHT,
            png,
        }),
    };
    event.validate().unwrap();
    let wire = serde_json::to_vec(&event).unwrap();
    assert!(wire.len() < MAX_MESSAGE_BYTES);
    let decoded: ServerEvent = serde_json::from_slice(&wire).unwrap();
    assert_eq!(decoded, event);
    assert!(event.diagnostic().to_string().len() < 220);
    assert!(!format!("{event:?}").contains("png"));
    let mut bad = serde_json::to_value(&event).unwrap();
    bad["WindowAsset"]["asset"]["Thumbnail"]["width"] = serde_json::json!(MAX_THUMBNAIL_WIDTH + 1);
    assert!(
        serde_json::from_value::<ServerEvent>(bad)
            .unwrap()
            .validate()
            .is_err()
    );
    let mut mismatch = serde_json::to_value(&event).unwrap();
    mismatch["WindowAsset"]["asset"]["Thumbnail"]["width"] = serde_json::json!(320);
    assert!(
        serde_json::from_value::<ServerEvent>(mismatch)
            .unwrap()
            .validate()
            .is_err()
    );
    let mut bad_b64 = serde_json::to_value(&event).unwrap();
    bad_b64["WindowAsset"]["asset"]["Thumbnail"]["png"] = serde_json::json!("abcd-!");
    assert!(serde_json::from_value::<ServerEvent>(bad_b64).is_err());
    let mut oversized = serde_json::to_value(event).unwrap();
    oversized["WindowAsset"]["asset"]["Thumbnail"]["png"] =
        serde_json::json!("A".repeat(MAX_THUMBNAIL_PNG_BYTES.div_ceil(3) * 4 + 4));
    assert!(serde_json::from_value::<ServerEvent>(oversized).is_err());
}

#[test]
fn unknown_taskbar_data_differs_from_known_no_progress() {
    use anyremote_session::{
        TaskbarProgress, TaskbarState, TaskbarValue, WindowAsset, WindowAssetKind,
    };
    let make = |asset| ServerEvent::WindowAsset {
        request_id: request(),
        window_id: 7,
        asset,
    };
    let unknown = make(WindowAsset::Unavailable(WindowAssetKind::TaskbarProgress));
    let no_progress = make(WindowAsset::TaskbarProgress(TaskbarProgress {
        state: TaskbarState::None,
        value: None,
    }));
    assert_ne!(
        serde_json::to_value(unknown).unwrap(),
        serde_json::to_value(no_progress).unwrap()
    );
    let invalid = make(WindowAsset::TaskbarProgress(TaskbarProgress {
        state: TaskbarState::Normal,
        value: Some(TaskbarValue {
            completed: 6,
            total: 5,
        }),
    }));
    assert!(invalid.validate().is_err());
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
        selected: true,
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
        app_name: None,
        app_group_id: None,
        process_id: 20,
        process_start_time: None,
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
        frame: None,
        mode: None,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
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
            workspace: None,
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
        workspace_origin: [0, 0],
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
            detached_feedback: false,
            presented_landings: false,
            layout_generation: None,
            attachment: 9,
            mapping_id: 4,
            window_id: 8,
            point,
        },
    };
    lookup([0, 16383]).validate().unwrap();
    for (generation, expected) in [(0, false), (1, true)] {
        let mut request = lookup([0, 0]);
        if let Command::WindowHitTest {
            layout_generation, ..
        } = &mut request.command
        {
            *layout_generation = Some(generation);
        }
        assert_eq!(request.validate().is_ok(), expected);
    }
    assert!(lookup([-1, 10]).validate().is_err());
    assert!(lookup([16384, 0]).validate().is_err());
    let reply = ServerEvent::WindowHitTest {
        supports_root_drag: false,
        supports_ordered_release: false,
        supports_source_landing: false,
        presented_landings: false,
        layout_generation: None,
        preserves_drag_modifiers: false,
        caption_menu: true,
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
        retained_press: None,
    };
    assert_eq!(roundtrip(&retired)?.request_id(), None);
    let retired_retained = ServerEvent::AttachmentRetired {
        attachment: 42,
        reason: RetirementReason::SourceClosed,
        cleanup: CleanupResult::Complete,
        retained_press: Some(request()),
    };
    assert_eq!(roundtrip(&retired_retained)?.request_id(), None);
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

#[test]
fn unfocused_hover_validates_mapping_and_point_and_requires_no_epoch() {
    use anyremote_session::{InputCommand, InputRequest};
    let valid = InputRequest {
        id: RequestId::new(1).unwrap(),
        attachment: 7,
        gesture: None,
        observe_root_drag: None,
        observe_root_resize: false,
        command: InputCommand::Hover {
            mapping_id: 3,
            point: [120, 45],
        },
    };
    valid.validate().unwrap();
    let encoded = serde_json::to_vec(&valid).unwrap();
    assert_eq!(
        serde_json::from_slice::<InputRequest>(&encoded).unwrap(),
        valid
    );

    let zero_mapping = InputRequest {
        command: InputCommand::Hover {
            mapping_id: 0,
            point: [10, 10],
        },
        ..valid.clone()
    };
    assert!(zero_mapping.validate().is_err());

    let negative_point = InputRequest {
        command: InputCommand::Hover {
            mapping_id: 3,
            point: [-1, 10],
        },
        ..valid.clone()
    };
    assert!(negative_point.validate().is_err());

    let wheel_valid = InputRequest {
        command: InputCommand::HoverWheel {
            mapping_id: 3,
            point: [120, 45],
            delta: -120,
            horizontal: false,
        },
        ..valid.clone()
    };
    wheel_valid.validate().unwrap();
    let wheel_zero_delta = InputRequest {
        command: InputCommand::HoverWheel {
            mapping_id: 3,
            point: [120, 45],
            delta: 0,
            horizontal: false,
        },
        ..valid
    };
    assert!(wheel_zero_delta.validate().is_err());

    let accepted = ServerEvent::InputResult {
        request_id: RequestId::new(1).unwrap(),
        attachment: 7,
        sequence: None,
        outcome: anyremote_session::InputOutcome::Accepted,
        state: Some(anyremote_session::InputSnapshot::default()),
        cleanup: None,
    };
    accepted.validate().unwrap();
}

#[test]
fn media_controls_protocol_roundtrips_and_validates_identities() -> anyhow::Result<()> {
    let watch = ControlRequest {
        id: request(),
        command: Command::SetMediaControlsWatch { enabled: true },
    };
    watch.validate()?;
    assert_eq!(
        serde_json::from_slice::<ControlRequest>(&serde_json::to_vec(&watch)?)?,
        watch
    );

    let invoke = ControlRequest {
        id: request(),
        command: Command::InvokeMediaControl {
            window_id: 9,
            action: MediaControlAction::PlayPause,
        },
    };
    invoke.validate()?;
    assert_eq!(
        serde_json::from_slice::<ControlRequest>(&serde_json::to_vec(&invoke)?)?,
        invoke
    );
    assert!(
        ControlRequest {
            id: request(),
            command: Command::InvokeMediaControl {
                window_id: 0,
                action: MediaControlAction::Next,
            },
        }
        .validate()
        .is_err()
    );

    let item = WindowMediaControls {
        window_id: 9,
        playing: true,
        can_previous: true,
        can_play_pause: true,
        can_next: true,
        title: Some("Track Title".into()),
        artist: Some("Artist Name".into()),
    };
    let watch_set = ServerEvent::MediaControlsWatchSet {
        request_id: request(),
        enabled: true,
        available: true,
        controls: vec![item.clone()],
    };
    assert_eq!(roundtrip(&watch_set)?.request_id(), Some(request()));

    let changed = ServerEvent::MediaControlsChanged {
        controls: vec![item.clone()],
    };
    assert_eq!(roundtrip(&changed)?.request_id(), None);

    let duplicate = ServerEvent::MediaControlsChanged {
        controls: vec![item.clone(), item.clone()],
    };
    assert!(duplicate.validate().is_err());

    let zero_window = ServerEvent::MediaControlsChanged {
        controls: vec![WindowMediaControls {
            window_id: 0,
            ..item.clone()
        }],
    };
    assert!(zero_window.validate().is_err());

    for action in [
        MediaControlAction::Previous,
        MediaControlAction::PlayPause,
        MediaControlAction::Next,
        MediaControlAction::Play,
        MediaControlAction::Pause,
        MediaControlAction::Stop,
    ] {
        let invoked = ServerEvent::MediaControlInvoked {
            request_id: request(),
            window_id: 9,
            action,
        };
        assert_eq!(roundtrip(&invoked)?.request_id(), Some(request()));
    }
    Ok(())
}
