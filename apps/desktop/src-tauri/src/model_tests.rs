use super::*;

#[test]
fn window_actions_validate_target_and_application() {
    let directory = Directory::demo().unwrap();
    assert!(directory.validate_open("code-main").is_ok());
    assert!(directory.validate_open("missing").is_err());
    assert!(directory.validate_open("../main").is_err());

    let mut missing_application = directory;
    missing_application
        .applications
        .retain(|app| app.id != "code");
    assert!(missing_application.validate_open("code-main").is_err());
}

#[test]
fn an_offline_backend_cannot_open_windows() {
    let mut directory = Directory::demo().unwrap();
    directory.backends[0].status = "offline".into();
    assert!(directory.validate_open("code-main").is_err());
}

#[test]
fn media_navigation_wraps_without_changing_playback_intent() {
    let mut directory = Directory::demo().unwrap();
    directory.media_sessions = vec![MediaSession {
        id: "test-player".into(),
        application_id: "music".into(),
        playing: false,
        track_index: 0,
        tracks: ["First", "Second", "Third"]
            .into_iter()
            .map(|title| Track {
                title: title.into(),
                artist: "Test artist".into(),
                duration: "3:00".into(),
            })
            .collect(),
    }];
    directory
        .control_media("test-player", MediaAction::Previous)
        .unwrap();
    assert_eq!(directory.media_sessions[0].track_index, 2);
    assert!(!directory.media_sessions[0].playing);
    directory
        .control_media("test-player", MediaAction::Toggle)
        .unwrap();
    directory
        .control_media("test-player", MediaAction::Next)
        .unwrap();
    assert_eq!(directory.media_sessions[0].track_index, 0);
    assert!(directory.media_sessions[0].playing);
}

#[test]
fn fixture_relationships_are_complete_and_identities_are_safe() {
    let directory = Directory::demo().unwrap();
    for window in &directory.windows {
        assert!(
            window
                .id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        );
        directory.validate_open(&window.id).unwrap();
    }
    for session in &directory.media_sessions {
        assert!(session.track_index < session.tracks.len());
    }
}
