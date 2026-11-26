use super::*;
use anyremote_session::{Geometry, WindowInfo};

fn source() -> EmbeddedDirectory {
    let window = WindowInfo {
        window_id: u64::MAX,
        app_id: u64::MAX - 1,
        role: WindowRole::Independent,
        parent_window_id: None,
        title: "Workspace".into(),
        process_id: 42,
        dpi: 96,
        monitor_dpi: 144,
        frame: None,
        mode: None,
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
        microphone_attachment: None,
        microphone_enabled: false,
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
fn projected_ids_keep_host_precision_and_only_independent_windows_are_candidates() {
    let config = RemoteConfig::profile(
        "windows".into(),
        "First".into(),
        "127.0.0.1:47990".parse().unwrap(),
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
