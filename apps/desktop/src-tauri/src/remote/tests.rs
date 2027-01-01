use super::*;
use anyremote_session::{Geometry, WindowInfo};

pub(super) fn source() -> EmbeddedDirectory {
    let window = WindowInfo {
        window_id: u64::MAX,
        app_id: u64::MAX - 1,
        role: WindowRole::Independent,
        parent_window_id: None,
        title: "Workspace".into(),
        app_name: None,
        app_group_id: None,
        process_id: 42,
        process_start_time: None,
        dpi: 96,
        monitor_dpi: 144,
        frame: None,
        mode: None,
        transient_popup: false,
        popup_anchor_remote: None,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 100, 100],
            client: [1, 10, 99, 99],
            capture_origin: [0, 0],
        },
        visible: true,
        enabled: true,
        minimized: false,
        foreground: false,
    };
    let owned = WindowInfo {
        window_id: 9,
        role: WindowRole::Owned,
        parent_window_id: Some(window.window_id),
        ..window.clone()
    };
    EmbeddedDirectory {
        desktop_ready_revision: Some(1),
        input_desktop: Some((1, anyremote_session::InputDesktopState::DefaultActive)),
        launchers: Vec::new(),
        app_search: false,
        launch_by_path: false,
        launcher_icons: false,
        windows_session: None,
        attachments: vec![Attachment {
            id: 7,
            connection_id: 21,
            target: anyremote_session::ViewTarget::Window {
                app_id: window.app_id,
                window_id: window.window_id,
            },
        }],
        selected_attachment: Some(7),
        session_id: Some(11),
        connection_id: Some(21),
        connected: true,
        remote_allowed: true,
        apps: vec![],
        windows: vec![window, owned],
        displays: vec![anyremote_session::DisplayInfo {
            display_id: u64::MAX,
            name: "Test display".into(),
            revision: 1,
            bounds: [-1280, 0, 0, 720],
            dpi: 144,
            primary: false,
        }],
        mapped_display: None,
        exchange_attachment: None,
        audio_session_supported: false,
        microphone_attachment: None,
        microphone_enabled: false,
        microphone_session_supported: false,
        microphone_demanded: false,
        microphone_capturing: false,
        microphone_error: None,
        tray_icons_supported: false,
        tray_icons: None,
        host_protocol_version: Some(anyremote_session::PROTOCOL_VERSION),
        host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        host_build: Some("test-build".to_owned()),
        mapped_window: Some(u64::MAX),
    }
}

pub(crate) fn snapshot(config: &RemoteConfig, attempt: Attempt) -> Directory {
    use anyremote_session::{
        AppInfo, AppState, CleanupResult, LauncherInfo, WindowsSessionInfo, WindowsSessionState,
    };
    let mut source = source();
    source.launchers.push(LauncherInfo {
        id: "Draw_A.v3".into(),
        label: "Text".into(),
    });
    source.apps.push(AppInfo {
        app_id: u64::MAX - 1,
        launcher_id: Some("Draw_A.v3".into()),
        label: "Text".into(),
        process_id: None,
        state: AppState::Running,
    });
    source.windows_session = Some(WindowsSessionInfo {
        windows_session_id: 1,
        session_identity: "test".into(),
        generation: 1,
        revision: 1,
        state: WindowsSessionState::RemoteAllowed,
        reason: None,
        cleanup: CleanupResult::Complete,
    });
    source.exchange_attachment = Some(7);
    source.microphone_attachment = Some(7);
    config.project(attempt, &source)
}

#[test]
fn tray_projection_distinguishes_loading_empty_and_explicit_opt_in_mapping() {
    let config = RemoteConfig::profile(
        "windows".into(),
        "First".into(),
        "127.0.0.1:24946".parse().unwrap(),
        PathBuf::new(),
    );
    let attempt = Attempt(3);
    let mut src = source();

    // 1. Unsupported by default
    let unsupported = config.project(attempt, &src);
    assert_eq!(
        unsupported.backends[0].tray_state,
        crate::model::TrayCatalogState::Unsupported
    );
    assert!(unsupported.tray_icons.is_empty());

    // 2. Supported, observation not yet completed -> Loading (Record 98 / 98.md:25)
    src.tray_icons_supported = true;
    src.tray_icons = None;
    let loading = config.project(attempt, &src);
    assert_eq!(
        loading.backends[0].tray_state,
        crate::model::TrayCatalogState::Loading
    );
    assert!(loading.tray_icons.is_empty());

    // 3. Supported, verified 0 icons -> Ready with empty list
    src.tray_icons = Some(Vec::new());
    let empty_ready = config.project(attempt, &src);
    assert_eq!(
        empty_ready.backends[0].tray_state,
        crate::model::TrayCatalogState::Ready
    );
    assert!(empty_ready.tray_icons.is_empty());

    // 4. Supported with 2 icons, default unmapped, only explicit opt-in marks mapped=true
    src.tray_icons = Some(vec![
        anyremote_session::TrayIconInfo {
            icon_id: "1001".into(),
            title: "OneDrive".into(),
            app_name: Some("Microsoft OneDrive".into()),
            app_group_id: None,
            process_id: None,
            icon_png: None,
            icon_png_unchanged: false,
            icon_frame_key: Some(11),
            icon_blank: false,
        },
        anyremote_session::TrayIconInfo {
            icon_id: "1002".into(),
            title: "7-Zip Agent".into(),
            app_name: None,
            app_group_id: None,
            process_id: None,
            icon_png: None,
            icon_png_unchanged: false,
            icon_frame_key: Some(22),
            icon_blank: true,
        },
    ]);
    let default_off = config.project(attempt, &src);
    assert_eq!(default_off.tray_icons.len(), 2);
    assert!(default_off.tray_icons.iter().all(|i| !i.mapped));
    assert_eq!(default_off.tray_icons[0].icon_frame_key, Some(11));
    assert!(!default_off.tray_icons[0].icon_blank);
    assert_eq!(default_off.tray_icons[1].icon_frame_key, Some(22));
    assert!(default_off.tray_icons[1].icon_blank);

    let opted_in = std::collections::BTreeSet::from(["1002".to_owned()]);
    let selective = config.project_with_tray(attempt, &src, &opted_in);
    assert!(!selective.tray_icons[0].mapped);
    assert!(selective.tray_icons[1].mapped);
    assert_eq!(selective.tray_icons[1].id, "r3-tray-11-21-1002");
}

#[test]
fn persisted_tray_icons_restore_across_disconnect_reconnect_and_app_restart() {
    let config = RemoteConfig::profile(
        "windows".into(),
        "First".into(),
        "127.0.0.1:24946".parse().unwrap(),
        PathBuf::new(),
    )
    .with_mapped_tray_icons(vec!["1002".into()]);
    let published = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Directory>::new()));
    let sink = published.clone();
    let session = RemoteSession::new(
        config,
        Attempt(4),
        None,
        move |dir| sink.lock().unwrap().push(dir),
        |_, _| {},
        |_| {},
    );

    let mut online = source();
    online.tray_icons_supported = true;
    online.tray_icons = Some(vec![
        anyremote_session::TrayIconInfo {
            icon_id: "1001".into(),
            title: "OneDrive".into(),
            app_name: None,
            app_group_id: None,
            process_id: None,
            icon_png: None,
            icon_png_unchanged: false,
            icon_frame_key: None,
            icon_blank: false,
        },
        anyremote_session::TrayIconInfo {
            icon_id: "1002".into(),
            title: "WeChat".into(),
            app_name: Some("WeChat".into()),
            app_group_id: None,
            process_id: None,
            icon_png: None,
            icon_png_unchanged: false,
            icon_frame_key: None,
            icon_blank: false,
        },
    ]);
    session
        .observer
        .event(EmbeddedEvent::Directory(Box::new(online.clone())));
    {
        let dirs = published.lock().unwrap();
        let last = dirs.last().unwrap();
        assert!(!last.tray_icons[0].mapped);
        assert!(last.tray_icons[1].mapped);
    }

    // Disconnect clears live mirrored tray icons immediately (Record 98) while
    // retaining persisted desired_tray_icons for the next connection.
    session
        .observer
        .event(EmbeddedEvent::Disconnected("network reset".into()));
    assert!(
        published
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .tray_icons
            .is_empty()
    );

    // Reconnect while remote app 1002 is temporarily closed, then reappears.
    let mut reconnected = online.clone();
    reconnected.connection_id = Some(22);
    reconnected.tray_icons = Some(vec![online.tray_icons.as_ref().unwrap()[0].clone()]);
    session
        .observer
        .event(EmbeddedEvent::Directory(Box::new(reconnected)));
    assert!(!published.lock().unwrap().last().unwrap().tray_icons[0].mapped);

    let mut returned = online;
    returned.connection_id = Some(22);
    session
        .observer
        .event(EmbeddedEvent::Directory(Box::new(returned)));
    let last = published.lock().unwrap().last().unwrap().clone();
    assert!(!last.tray_icons[0].mapped);
    assert!(last.tray_icons[1].mapped);
}

#[test]
fn projected_ids_keep_host_precision_and_only_independent_windows_are_candidates() {
    let config = RemoteConfig::profile(
        "windows".into(),
        "First".into(),
        "127.0.0.1:24946".parse().unwrap(),
        PathBuf::new(),
    );
    let attempt = Attempt(2);
    let mut source = source();
    let result = config.project(attempt, &source);
    assert_eq!(result.windows.len(), 1);
    assert_eq!(result.displays[0].id, "r2-d-11-21-18446744073709551615");
    assert_eq!(result.displays[0].width, 1280);
    assert_eq!(result.applications.len(), 1);
    assert_eq!(result.applications[0].name, "Windows 进程 42");
    assert_eq!(result.windows[0].id, "r2-w-11-21-18446744073709551615");
    assert_eq!(result.mappings[0].window_id, result.windows[0].id);
    assert!(result.backends[0].microphone.is_none());
    source.microphone_attachment = Some(7);
    source.microphone_enabled = true;
    let projected = config
        .project(attempt, &source)
        .backends
        .remove(0)
        .microphone
        .expect("selected microphone");
    assert_eq!(projected.token, "r2-m-11-21-7");
    assert_eq!(projected.target_id, result.windows[0].id);
    assert!(projected.enabled);
    source.selected_attachment = None;
    assert!(
        config.project(attempt, &source).backends[0]
            .microphone
            .is_none()
    );
    source.connection_id = Some(22);
    assert_ne!(
        config.project(attempt, &source).windows[0].id,
        result.windows[0].id
    );
}

#[test]
fn launcher_icon_follows_the_foreground_instance_and_uses_stable_window_ids() {
    use anyremote_session::{AppInfo, AppState, LauncherInfo};
    let config = RemoteConfig::profile(
        "host".into(),
        "Host".into(),
        ([127, 0, 0, 1], 4711).into(),
        PathBuf::new(),
    );
    let mut state = source();
    state.apps = ["editor", "editor", "idle"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| AppInfo {
            app_id: i as u64 + 1,
            launcher_id: Some(id.into()),
            label: "Same".into(),
            process_id: None,
            state: AppState::Running,
        })
        .collect();
    state.launchers = ["editor", "idle"]
        .map(|id| LauncherInfo {
            id: id.into(),
            label: "Same".into(),
        })
        .to_vec();
    let template = state.windows[0].clone();
    state.windows = vec![
        WindowInfo {
            app_id: 1,
            window_id: 4,
            minimized: true,
            ..template.clone()
        },
        WindowInfo {
            app_id: 1,
            window_id: 5,
            ..template.clone()
        },
        WindowInfo {
            app_id: 2,
            window_id: 7,
            foreground: true,
            ..template.clone()
        },
        WindowInfo {
            app_id: 3,
            window_id: 1,
            role: WindowRole::Owned,
            ..template.clone()
        },
        WindowInfo {
            app_id: 3,
            window_id: 2,
            visible: false,
            ..template
        },
    ];
    let icons = |state: &EmbeddedDirectory, attempt| {
        let commands = config
            .project(Attempt(attempt), state)
            .backends
            .remove(0)
            .commands;
        commands
            .launchers
            .into_iter()
            .map(|l| commands.launcher_windows.get(&l.token).cloned())
            .collect::<Vec<_>>()
    };
    assert_eq!(icons(&state, 8), [Some("r8-w-11-21-7".into()), None]);
    state.windows[2].foreground = false;
    state.windows.reverse();
    assert_eq!(icons(&state, 9), [Some("r9-w-11-21-5".into()), None]);
    state.windows.retain(|w| w.minimized);
    assert_eq!(icons(&state, 8), [Some("r8-w-11-21-4".into()), None]);
    // A search result may still be visible while its new window appears.
    // Its running icon follows the same directory even without a preset entry.
    state.launchers.clear();
    let commands = config
        .project(Attempt(8), &state)
        .backends
        .remove(0)
        .commands;
    assert!(commands.launchers.is_empty());
    assert_eq!(
        commands
            .launcher_windows
            .get("r8-launch-11-21-editor")
            .map(String::as_str),
        Some("r8-w-11-21-4"),
    );
}

#[test]
fn launcher_icon_reads_are_scoped_to_advertised_sources_kind_and_connection() {
    use anyremote_session::{LauncherInfo, WindowAsset, WindowBitmap};
    use assets::PendingAsset;
    let config = RemoteConfig::profile(
        "host".into(),
        "Host".into(),
        ([127, 0, 0, 1], 4712).into(),
        PathBuf::new(),
    );
    let remote = RemoteSession::new(config, Attempt(1), None, |_| {}, |_, _| {}, |_| {});
    let directory = |launcher_icons, advertised| {
        let mut state = source();
        state.launcher_icons = launcher_icons;
        if advertised {
            state.launchers.push(LauncherInfo {
                id: "editor".into(),
                label: "Text".into(),
            });
        }
        remote
            .observer
            .event(EmbeddedEvent::Directory(Box::new(state)));
    };
    directory(false, true);
    let read = |key, kind| tauri::async_runtime::block_on(remote.read_asset(key, kind));
    let key = "launch-11-21-editor";
    assert_eq!(
        read(key, WindowAssetKind::Icon),
        Ok(WindowAsset::Unavailable(WindowAssetKind::Icon))
    );
    assert!(read("launch-11-21-other", WindowAssetKind::Icon).is_err());
    assert!(read("launch-11-22-editor", WindowAssetKind::Icon).is_err());
    assert!(read(key, WindowAssetKind::Thumbnail).is_err());
    assert_eq!(remote.observer.observed.lock().unwrap().next_id, 0);
    directory(true, true);
    let pending = || {
        let (done, reply) = tokio::sync::watch::channel(None);
        remote.observer.observed.lock().unwrap().reads.insert(
            1,
            PendingAsset {
                target: AssetTarget::LauncherIcon("editor".into()),
                done,
            },
        );
        reply
    };
    let pixel = WindowBitmap {
        width: 1,
        height: 1,
        rgba: vec![10, 20, 30, 255],
    };
    let response = |connection_id, launcher_id: &str| EmbeddedEvent::LauncherIcon {
        id: 1,
        connection_id,
        launcher_id: launcher_id.into(),
        icon: Some(pixel.clone()),
    };
    for event in [
        response(99, "editor"),
        response(21, "other"),
        EmbeddedEvent::WindowAsset {
            id: 1,
            connection_id: 21,
            window_id: 1,
            asset: WindowAsset::Icon(pixel.clone()),
        },
    ] {
        let reply = pending();
        remote.observer.event(event);
        assert!(reply.borrow().as_ref().unwrap().is_err());
    }
    let reply = pending();
    remote.observer.event(response(21, "editor"));
    assert_eq!(
        reply.borrow().as_ref().unwrap().as_deref().unwrap(),
        &WindowAsset::Icon(pixel.clone())
    );
    let reply = pending();
    directory(true, false);
    remote.observer.event(response(21, "editor"));
    assert!(reply.has_changed().is_err());
    assert!(read(key, WindowAssetKind::Icon).is_err());
}

#[test]
fn desktop_discovered_windows_prefer_managed_label_then_source_app_name_then_pid() {
    let config = RemoteConfig::profile(
        "work".into(),
        "Work".into(),
        ([127, 0, 0, 1], 4713).into(),
        "test.json".into(),
    );
    let mut state = source();
    assert_eq!(
        config.project(Attempt(1), &state).applications[0].name,
        "Windows 进程 42"
    );

    state.windows[0].app_name = Some("Visual Studio Code".into());
    assert_eq!(
        config.project(Attempt(1), &state).applications[0].name,
        "Visual Studio Code"
    );

    state.apps.push(anyremote_session::AppInfo {
        app_id: state.windows[0].app_id,
        launcher_id: Some("vscode".into()),
        label: "Code Insiders".into(),
        process_id: Some(42),
        state: anyremote_session::AppState::Running,
    });
    assert_eq!(
        config.project(Attempt(1), &state).applications[0].name,
        "Code Insiders"
    );
}

#[test]
fn attached_window_stays_opening_until_first_frame_presents() {
    let config = RemoteConfig::profile(
        "work".into(),
        "Work".into(),
        ([127, 0, 0, 1], 4713).into(),
        "test.json".into(),
    );
    let published = Arc::new(Mutex::new(Vec::<Directory>::new()));
    let sink = published.clone();
    let remote = RemoteSession::new(
        config,
        Attempt(1),
        None,
        move |dir| sink.lock().unwrap().push(dir),
        |_, _| {},
        |_| {},
    );

    let dir = source();
    let attachment = dir.attachments[0].clone();
    let window_id = attachment.target.window_id().unwrap();
    remote
        .observer
        .event(EmbeddedEvent::Directory(Box::new(dir)));
    {
        let history = published.lock().unwrap();
        let latest = history.last().unwrap();
        assert!(latest.mappings.is_empty());
        assert!(latest.windows[0].opening);
    }

    remote.observer.event(EmbeddedEvent::WindowPresentation {
        session_id: 11,
        connection_id: 21,
        attachment: attachment.id,
        window_id,
        generation: 1,
        state: anyremote_debug_client::WindowPresentation::Ready { mapping_id: 1 },
    });
    {
        let history = published.lock().unwrap();
        let latest = history.last().unwrap();
        assert_eq!(latest.mappings.len(), 1);
        assert_eq!(latest.mappings[0].window_id, latest.windows[0].id);
        assert!(!latest.windows[0].opening);
    }
}

#[test]
fn png_thumbnail_artwork_passes_through_without_reencoding() {
    use super::assets::Artwork;
    use anyremote_session::{WindowAsset, WindowPng};
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, 640, 360);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![42u8; 640 * 360 * 3]).unwrap();
        writer.finish().unwrap();
    }
    let expected_url = format!("data:image/png;base64,{}", STANDARD.encode(&png));
    let artwork = Artwork::from_asset(WindowAsset::Thumbnail(WindowPng {
        width: 640,
        height: 360,
        png,
    }))
    .unwrap();
    match artwork {
        Artwork::Image(thumb) => {
            assert_eq!(thumb.width.get(), 640);
            assert_eq!(thumb.height.get(), 360);
            assert_eq!(thumb.url, expected_url);
        }
        _ => panic!("expected image artwork"),
    }
    assert!(
        Artwork::from_asset(WindowAsset::Thumbnail(WindowPng {
            width: 640,
            height: 360,
            png: vec![0; 24],
        }))
        .is_err()
    );
}

#[test]
fn restricted_session_status_reports_transient_disconnect_or_lock_without_local_return() {
    use anyremote_session::{
        CleanupResult, WindowsSessionInfo, WindowsSessionReason, WindowsSessionState,
    };
    let config = RemoteConfig::profile(
        "work".into(),
        "Work".into(),
        ([127, 0, 0, 1], 4713).into(),
        "test.json".into(),
    );
    let project = |state, reason| {
        let mut src = source();
        src.remote_allowed = false;
        src.windows_session = Some(WindowsSessionInfo {
            windows_session_id: 1,
            session_identity: "test".into(),
            generation: 1,
            revision: 2,
            state,
            reason,
            cleanup: CleanupResult::Complete,
        });
        config.project(Attempt(1), &src).backends[0]
            .description
            .clone()
    };

    assert_eq!(
        project(
            WindowsSessionState::Returning,
            Some(WindowsSessionReason::Locked)
        ),
        "远端 Windows 会话已锁定。"
    );
    assert_eq!(
        project(
            WindowsSessionState::Returning,
            Some(WindowsSessionReason::Disconnected)
        ),
        "远端 Windows 会话已结束或断开。"
    );
    assert_eq!(
        project(
            WindowsSessionState::Returning,
            Some(WindowsSessionReason::Unavailable)
        ),
        "等待 Windows 会话允许远程访问。"
    );
    assert_eq!(
        project(
            WindowsSessionState::Returning,
            Some(WindowsSessionReason::ExplicitReturn)
        ),
        "正在将控制权交还给远端电脑。"
    );
    assert_eq!(
        project(
            WindowsSessionState::LocalOnly,
            Some(WindowsSessionReason::LocalTakeover)
        ),
        "远端电脑正在本地使用此会话。"
    );
}

#[test]
fn minimized_window_ignores_iconic_rect_for_aspect_size() {
    use anyremote_session::WindowMode;

    assert_eq!(
        super::window_aspect_size(
            true,
            Some(WindowMode::Minimized),
            [-32000, -32000, -31840, -31972]
        ),
        None
    );
    assert_eq!(
        super::window_aspect_size(
            false,
            Some(WindowMode::Minimized),
            [-32000, -32000, -31840, -31972]
        ),
        None
    );
    assert_eq!(
        super::window_aspect_size(false, Some(WindowMode::Normal), [100, 50, 1700, 1050]),
        Some((1600, 1000))
    );
    assert_eq!(
        super::window_aspect_size(false, None, [100, 100, 100, 200]),
        None
    );
}

#[test]
fn host_compatibility_classifies_matching_older_and_newer_versions() {
    let same = super::evaluate_host_compatibility(Some("0.1.0"), "0.1.0", Some("abc"), 4);
    assert_eq!(same.state, "compatible");
    assert_eq!(same.protocol_version, 4);

    let legacy_missing = super::evaluate_host_compatibility(None, "0.1.0", None, 4);
    assert_eq!(legacy_missing.state, "hostOlder");

    let older_host = super::evaluate_host_compatibility(Some("0.1.0"), "0.2.0", None, 4);
    assert_eq!(older_host.state, "hostOlder");

    let newer_host = super::evaluate_host_compatibility(Some("0.3.0"), "0.2.0", None, 4);
    assert_eq!(newer_host.state, "clientOlder");
}

#[test]
fn reconnect_window_matching_requires_exact_remote_process_instance() {
    use anyremote_debug_client::MappedWindowPlacement;
    let placement = MappedWindowPlacement {
        bounds: [100, 120, 1200, 900],
        maximized: false,
        minimized: false,
    };
    let make_win = |window_id: u64, pid: u32, start: u64, title: &str, group: &str| {
        let mut w = source().windows.remove(0);
        w.window_id = window_id;
        w.process_id = pid;
        w.process_start_time = Some(start);
        w.title = title.into();
        w.app_group_id = Some(group.into());
        w.visible = true;
        w.minimized = false;
        w
    };
    let snapshots = vec![
        super::ReconnectWindowSnapshot {
            process_id: 500,
            process_start_time: 1000,
            app_group_id: Some("chrome".into()),
            title: "Docs".into(),
            topology: "topo-a".into(),
            placement: Some(placement),
            is_primary: true,
        },
        super::ReconnectWindowSnapshot {
            process_id: 600,
            process_start_time: 2000,
            app_group_id: Some("wechat".into()),
            title: "WeChat".into(),
            topology: "topo-a".into(),
            placement: Some(placement),
            is_primary: false,
        },
    ];
    let live = vec![
        // Same process instance (new window_id after host restart) -> MUST match.
        make_win(9001, 500, 1000, "Docs", "chrome"),
        // Restarted WeChat (same PID reused or different start time) -> MUST NOT match.
        make_win(9002, 600, 9999, "WeChat", "wechat"),
        // Restarted WeChat (new PID) -> MUST NOT match.
        make_win(9003, 700, 3000, "WeChat", "wechat"),
    ];
    let matched = super::match_reconnect_windows(&snapshots, &live, "topo-a");
    assert_eq!(matched, vec![(9001, Some(placement))]);

    // When display topology changed while disconnected (e.g. VR glasses unplugged),
    // the same live window still remaps, but the stale topology's explicit placement
    // is dropped (`None`) so `resolve_placement_hint` restores the new topology's layout.
    let matched_other_topo = super::match_reconnect_windows(&snapshots, &live, "topo-b");
    assert_eq!(matched_other_topo, vec![(9001, None)]);
}

#[test]
fn fixed_size_or_non_maximizable_dialogs_never_inherit_or_overwrite_app_layout_slots() {
    use anyremote_debug_client::MappedWindowPlacement;
    use anyremote_session::WindowFrame;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::window_layout_store::WindowLayoutStore::new(
        dir.path().to_path_buf(),
    ));
    let topo = crate::window_layout_store::current_topology_key();
    let main_saved = MappedWindowPlacement {
        bounds: [-7, 0, 967, 1039],
        maximized: false,
        minimized: false,
    };
    store.record_app_placement("r1", &topo, "app-chat", 0, main_saved);

    let mut directory = source();
    let template = directory.windows[0].clone();
    let main_win = WindowInfo {
        window_id: 100,
        app_id: 50,
        app_group_id: Some("app-chat".into()),
        frame: Some(WindowFrame {
            system_caption: false,
            can_minimize: true,
            can_maximize: true,
            can_resize: true,
        }),
        ..template.clone()
    };
    let fixed_login = WindowInfo {
        window_id: 101,
        app_id: 50,
        app_group_id: Some("app-chat".into()),
        frame: Some(WindowFrame {
            system_caption: false,
            can_minimize: true,
            can_maximize: false,
            can_resize: false,
        }),
        ..template.clone()
    };
    let non_max_dialog = WindowInfo {
        window_id: 102,
        app_id: 50,
        app_group_id: Some("app-chat".into()),
        frame: Some(WindowFrame {
            system_caption: false,
            can_minimize: true,
            can_maximize: false,
            can_resize: true,
        }),
        ..template
    };
    directory.windows = vec![main_win, fixed_login, non_max_dialog];

    let config = RemoteConfig::profile(
        "r1".into(),
        "Host".into(),
        "127.0.0.1:12345".parse().unwrap(),
        PathBuf::from("client.json"),
    );
    let session = RemoteSession::new(
        config,
        Attempt(1),
        Some(store.clone()),
        |_| {},
        |_, _| {},
        |_| {},
    );
    let observer = session.observer.clone();
    {
        let mut obs = observer.observed.lock().unwrap();
        obs.connection = Some((11, 21));
        obs.allowed = true;
        obs.active_topology = topo.clone();
        obs.last_source = Some(directory);

        // Resizable+maximizable main window inherits the saved slot.
        assert_eq!(
            observer.resolve_placement_hint(&mut obs, 100, None, false),
            Some(main_saved)
        );
        // Fixed-size and non-maximizable dialogs sharing app_group_id must NOT
        // inherit the main window's saved bounds (avoiding top-left corner pin).
        assert_eq!(
            observer.resolve_placement_hint(&mut obs, 101, None, false),
            None
        );
        assert_eq!(
            observer.resolve_placement_hint(&mut obs, 102, None, false),
            None
        );
    }

    // Moving/closing the login dialog must NOT overwrite slot 0 in WindowLayoutStore.
    observer.event(EmbeddedEvent::WindowPositionChanged {
        connection_id: 21,
        window_id: 101,
        placement: MappedWindowPlacement {
            bounds: [400, 300, 696, 688],
            maximized: false,
            minimized: false,
        },
    });
    assert_eq!(
        store.resolve_exact_slot_placement("r1", &topo, "app-chat", 0),
        Some(main_saved)
    );

    // Minimizing a snapped main window reports Win32's stale rcNormalPosition;
    // it must NEVER overwrite the saved snapped bounds in WindowLayoutStore or
    // replace live non-minimized bounds.
    observer.event(EmbeddedEvent::WindowPositionChanged {
        connection_id: 21,
        window_id: 100,
        placement: main_saved,
    });
    observer.event(EmbeddedEvent::WindowPositionChanged {
        connection_id: 21,
        window_id: 100,
        placement: MappedWindowPlacement {
            bounds: [200, 150, 1000, 750],
            maximized: false,
            minimized: true,
        },
    });
    assert_eq!(
        store.resolve_exact_slot_placement("r1", &topo, "app-chat", 0),
        Some(main_saved)
    );
    let live = observer
        .observed
        .lock()
        .unwrap()
        .live_positions
        .get(&100)
        .copied()
        .unwrap();
    assert_eq!(live.bounds, main_saved.bounds);
    assert!(live.minimized);
}

#[test]
fn host_session_restart_clears_ephemeral_live_positions_while_same_session_keeps_them() {
    use anyremote_debug_client::MappedWindowPlacement;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(crate::window_layout_store::WindowLayoutStore::new(
        dir.path().to_path_buf(),
    ));
    let config = RemoteConfig::profile(
        "r1".into(),
        "Host".into(),
        "127.0.0.1:12345".parse().unwrap(),
        PathBuf::from("client.json"),
    );
    let session = RemoteSession::new(config, Attempt(7), Some(store), |_| {}, |_, _| {}, |_| {});
    let observer = session.observer.clone();

    let mut dir1 = source();
    dir1.session_id = Some(100);
    dir1.connection_id = Some(1);
    observer.event(EmbeddedEvent::Directory(Box::new(dir1.clone())));

    let saved = MappedWindowPlacement {
        bounds: [10, 20, 1210, 920],
        maximized: true,
        minimized: false,
    };
    {
        let mut obs = observer.observed.lock().unwrap();
        obs.live_positions.insert(42, saved);
        obs.window_slots.insert(42, ("app-a".into(), 0));
    }

    // Disconnect and reconnect to the SAME host session: live cache stays intact.
    observer.disconnected("network hiccup");
    let mut dir1_reconnect = dir1.clone();
    dir1_reconnect.connection_id = Some(2);
    observer.event(EmbeddedEvent::Directory(Box::new(dir1_reconnect)));
    {
        let obs = observer.observed.lock().unwrap();
        assert_eq!(obs.live_positions.get(&42).copied(), Some(saved));
        assert!(obs.window_slots.contains_key(&42));
    }

    // Host restarts with a brand-new session_id: ephemeral window_id caches clear.
    let mut dir2 = dir1;
    dir2.session_id = Some(101);
    dir2.connection_id = Some(3);
    observer.event(EmbeddedEvent::Directory(Box::new(dir2)));
    {
        let obs = observer.observed.lock().unwrap();
        assert!(obs.live_positions.is_empty());
        assert!(obs.window_slots.is_empty());
    }
}

#[test]
fn coalesced_asset_waiter_survives_leader_cancel_and_abandoned_queue_read_cleans_up() {
    use anyremote_session::{WindowAsset, WindowBitmap};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let config = RemoteConfig::profile(
            "r1".into(),
            "Host".into(),
            "127.0.0.1:12345".parse().unwrap(),
            PathBuf::from("client.json"),
        );
        let session = RemoteSession::new(config, Attempt(8), None, |_| {}, |_, _| {}, |_| {});
        {
            let mut obs = session.observer.observed.lock().unwrap();
            obs.connection = Some((11, 21));
            obs.allowed = true;
        }

        // Saturate all metadata permits so reads stay queued in `pool.acquire()`.
        let permit_count = session.metadata_slots.available_permits() as u32;
        let held_permits = session
            .metadata_slots
            .acquire_many(permit_count)
            .await
            .unwrap();

        let leader_session = session.clone();
        let leader = tokio::spawn(async move {
            leader_session
                .read_asset("w-11-21-77", WindowAssetKind::Icon)
                .await
        });
        tokio::task::yield_now().await;

        let waiter_session = session.clone();
        let waiter = tokio::spawn(async move {
            waiter_session
                .read_asset("w-11-21-77", WindowAssetKind::Icon)
                .await
        });
        tokio::task::yield_now().await;

        // Abort the leader while the read is still queued; the coalesced waiter
        // must keep the pending entry alive and receive the completed icon.
        leader.abort();
        let _ = leader.await;
        tokio::task::yield_now().await;

        let read_id = {
            let obs = session.observer.observed.lock().unwrap();
            assert_eq!(obs.reads.len(), 1);
            *obs.reads.keys().next().unwrap()
        };

        let expected = WindowAsset::Icon(WindowBitmap {
            width: 2,
            height: 2,
            rgba: [12, 34, 56, 255].repeat(4),
        });
        session.observer.complete_asset(
            read_id,
            21,
            AssetTarget::Window(77, WindowAssetKind::Icon),
            expected.clone(),
        );
        let got = waiter.await.unwrap().unwrap();
        assert_eq!(got, expected);

        // When ALL callers drop while queued for a permit, releasing the permit
        // must cause the decoupled driver to remove the entry cleanly without
        // attempting any host RPC.
        let orphan_session = session.clone();
        let orphan = tokio::spawn(async move {
            orphan_session
                .read_asset("w-11-21-78", WindowAssetKind::Icon)
                .await
        });
        tokio::task::yield_now().await;
        assert_eq!(session.observer.observed.lock().unwrap().reads.len(), 1);
        orphan.abort();
        let _ = orphan.await;
        drop(held_permits);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(session.observer.observed.lock().unwrap().reads.is_empty());
    });
}

#[test]
fn desktop_exit_placement_preserves_local_placement_and_retries_cleanup_errors() {
    use anyremote_debug_client::MappedWindowPlacement;

    let placement = MappedWindowPlacement {
        bounds: [100, 120, 1100, 820],
        maximized: true,
        minimized: false,
    };
    let saved = super::SavedDesktopWindow {
        window_id: 42,
        topology: "topo-a".into(),
        client_placement: Some(placement),
    };
    assert_eq!(
        super::resolve_desktop_exit_placement(&saved, "topo-a"),
        Some(placement)
    );
    assert_eq!(
        super::resolve_desktop_exit_placement(&saved, "topo-b"),
        None
    );

    assert!(super::is_retryable_desktop_cleanup_error(
        "remote cleanup is pending"
    ));
    assert!(super::is_retryable_desktop_cleanup_error(
        "host is still restoring the source viewport"
    ));
    assert!(super::is_retryable_desktop_cleanup_error(
        "尚未完成上一次窗口操作"
    ));
    assert!(!super::is_retryable_desktop_cleanup_error(
        "display not found"
    ));
}
