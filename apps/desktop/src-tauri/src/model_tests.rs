use super::*;

#[test]
fn document_actions_cannot_cross_application_boundaries() {
    let directory = Directory::demo().unwrap();
    assert!(
        directory
            .validate_open("code-main", Some("workspace-tsx"))
            .is_ok()
    );
    assert!(
        directory
            .validate_open("code-main", Some("assets"))
            .is_err()
    );
    assert!(directory.validate_open("../main", None).is_err());
}

#[test]
fn an_offline_backend_cannot_open_windows() {
    let mut directory = Directory::demo().unwrap();
    directory.backends[0].status = "offline".into();
    assert!(directory.validate_open("code-main", None).is_err());
}

#[test]
fn media_navigation_wraps_without_changing_playback_intent() {
    let mut directory = Directory::demo().unwrap();
    directory
        .control_media("focus-player", MediaAction::Previous)
        .unwrap();
    assert_eq!(directory.media_sessions[0].track_index, 2);
    assert!(!directory.media_sessions[0].playing);
    directory
        .control_media("focus-player", MediaAction::Toggle)
        .unwrap();
    directory
        .control_media("focus-player", MediaAction::Next)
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
        directory.validate_open(&window.id, None).unwrap();
    }
    for document in &directory.documents {
        directory
            .validate_open(&document.window_id, Some(&document.id))
            .unwrap();
    }
    for session in &directory.media_sessions {
        assert!(session.track_index < session.tracks.len());
    }
}
