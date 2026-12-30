use super::*;
use crate::remote::tests::source;

impl Observation {
    fn window_event(
        &mut self,
        target: Target,
        attachment: u64,
        generation: u64,
        state: WindowPresentation,
        admitted: bool,
    ) {
        self.event(
            attachment,
            Frame {
                target,
                generation,
                last_ready_generation: None,
                display_revision: None,
                state,
            },
            admitted,
        );
    }
}

#[test]
fn delayed_ready_from_a_previous_connection_cannot_activate_a_reused_window_or_attachment() {
    use crate::remote::{EmbeddedEvent, RemoteConfig};
    let config = RemoteConfig::profile(
        "test".into(),
        "Test".into(),
        "127.0.0.1:1".parse().unwrap(),
        Default::default(),
    );
    let remote = RemoteSession::new(config, Attempt(3), None, |_| {}, |_, _| {}, |_| {});
    let first = source();
    let window = first.windows[0].window_id;
    let event = |connection, generation, state| EmbeddedEvent::WindowPresentation {
        session_id: 11,
        connection_id: connection,
        attachment: 7,
        window_id: window,
        generation,
        state,
    };
    remote
        .observer
        .event(EmbeddedEvent::Directory(Box::new(first)));
    let presented = PresentedView {
        target_id: Attempt(3).window(11, 21, window),
        grant: Grant::from_directory(&source()),
        attachment: 7,
        generation: 8,
    };
    remote
        .observer
        .event(event(21, 8, WindowPresentation::Ready { mapping_id: 3 }));
    assert!(remote.presented_target(&presented).is_some());

    // A follow-up viewport renegotiation (e.g. an external window manager snap
    // or maximize transition right after SW_SHOWNA) keeps the same window
    // receipt focusable until it fails or switches connection.
    remote
        .observer
        .event(event(21, 9, WindowPresentation::Pending));
    assert!(remote.presented_target(&presented).is_some());
    remote
        .observer
        .event(event(21, 9, WindowPresentation::Ready { mapping_id: 4 }));
    assert!(remote.presented_target(&presented).is_some());

    remote.observer.event(event(
        21,
        10,
        WindowPresentation::Failed("viewport failed".into()),
    ));
    assert!(remote.presented_target(&presented).is_none());
    remote
        .observer
        .event(event(21, 11, WindowPresentation::Pending));
    assert!(remote.presented_target(&presented).is_none());

    let mut next = source();
    next.connection_id = Some(22);
    next.attachments[0].connection_id = 22;
    remote
        .observer
        .event(EmbeddedEvent::Directory(Box::new(next)));
    let new = PresentedView {
        target_id: Attempt(3).window(11, 22, window),
        ..presented.clone()
    };
    remote
        .observer
        .event(event(21, 8, WindowPresentation::Ready { mapping_id: 3 }));
    assert!(remote.presented_target(&new).is_none());
    remote
        .observer
        .event(event(22, 8, WindowPresentation::Ready { mapping_id: 1 }));
    assert!(remote.presented_target(&new).is_some());
    assert!(remote.presented_target(&presented).is_none());
}

#[test]
fn only_current_selected_attachment_and_viewport_can_complete_an_open() {
    let mut frames = Observation::default();
    let source = source();
    let w = Target::Window(source.windows[0].window_id);
    let _watch = frames.begin(w, None, None);
    frames.window_event(w, 6, 80, WindowPresentation::Ready { mapping_id: 1 }, false);
    frames.window_event(w, 7, 1, WindowPresentation::Pending, false);
    assert!(frames.result(Some(6)).is_none());
    frames.directory(&source, None, false, Grant::from_directory(&source));
    assert!(frames.result(Some(7)).is_none());
    frames.window_event(w, 6, 81, WindowPresentation::Failed("old".into()), false);
    frames.window_event(
        Target::Window(source.windows[0].window_id - 1),
        7,
        99,
        WindowPresentation::Ready { mapping_id: 1 },
        false,
    );
    frames.window_event(w, 7, 2, WindowPresentation::Pending, true);
    frames.window_event(w, 7, 1, WindowPresentation::Ready { mapping_id: 1 }, true);
    assert!(frames.result(Some(7)).is_none());
    frames.window_event(w, 7, 2, WindowPresentation::Ready { mapping_id: 2 }, true);
    assert!(frames.result(None).is_none());
    assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
    // A new open / refocus can see an earlier real frame without waiting
    // for another update from a static window.
    frames.opening.take();
    let _again = frames.begin(w, Some(7), None);
    assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
}

#[test]
fn first_correlated_failure_survives_retirement_and_rejects_late_frames() {
    let mut source = source();
    let w = Target::Window(source.windows[0].window_id);
    let mut frames = Observation::default();
    let _watch = frames.begin(w, None, None);
    frames.directory(&source, None, false, Grant::from_directory(&source));
    frames.window_event(
        w,
        7,
        1,
        WindowPresentation::Failed("viewport declined".into()),
        true,
    );
    source.attachments.clear();
    frames.directory(&source, None, false, Grant::from_directory(&source));
    frames.window_event(w, 7, 1, WindowPresentation::Ready { mapping_id: 2 }, false);
    assert!(
        frames
            .result(None)
            .unwrap()
            .unwrap_err()
            .contains("viewport declined")
    );
    assert_eq!(frames.ready(w, 7), None);
    frames.invalidate("connection ended");
    assert_eq!(frames.ready(w, 7), None);
}

#[test]
fn refocusing_a_retained_view_can_render_a_new_viewport_after_an_older_failure() {
    let source = source();
    let window = Target::Window(source.windows[0].window_id);
    let mut frames = Observation::default();
    frames.window_event(
        window,
        7,
        1,
        WindowPresentation::Failed("old viewport".into()),
        true,
    );
    let _watch = frames.begin(window, Some(7), None);
    frames.directory(&source, None, false, Grant::from_directory(&source));
    frames.window_event(window, 7, 2, WindowPresentation::Pending, true);
    assert!(frames.result(Some(7)).is_none());
    frames.window_event(
        window,
        7,
        2,
        WindowPresentation::Ready { mapping_id: 4 },
        true,
    );
    assert_eq!(frames.result(Some(7)), Some(Ok((7, 2))));
}

#[test]
fn a_revoked_grant_or_disappearing_window_cannot_complete_with_cached_pixels() {
    let mut source = source();
    let w = Target::Window(source.windows[0].window_id);
    let mut frames = Observation::default();
    frames.window_event(w, 7, 1, WindowPresentation::Ready { mapping_id: 1 }, true);
    let _watch = frames.begin(w, Some(7), Some(Grant::from_directory(&source)));
    source.input_desktop = Some((88, anyremote_session::InputDesktopState::DefaultActive));
    frames.directory(&source, None, false, Grant::from_directory(&source));
    assert!(frames.result(Some(7)).unwrap().is_err());
    let _watch = frames.begin(w, Some(7), None);
    source.windows.clear();
    frames.directory(&source, None, false, Grant::from_directory(&source));
    assert!(frames.result(Some(7)).unwrap().is_err());
    source.remote_allowed = false;
    frames.directory(&source, None, false, Grant::from_directory(&source));
    assert_eq!(frames.ready(w, 7), None);
}

#[test]
fn cleanup_owns_only_the_new_live_attachment_on_its_original_connection() {
    let source = source();
    let w = Target::Window(source.windows[0].window_id);
    let mut state = super::super::Observation {
        connection: Some((11, 21)),
        allowed: true,
        attachments: source.attachments.clone(),
        ..Default::default()
    };
    let _watch = state.presentation.begin(w, Some(7), None);
    assert_eq!(
        state
            .presentation
            .opening
            .as_ref()
            .unwrap()
            .owned_attachment(&state, (11, 21)),
        None
    );
    let _watch = state.presentation.begin(w, None, None);
    state.presentation.creating(w);
    state
        .presentation
        .directory(&source, None, false, Grant::from_directory(&source));
    let ours = state.presentation.opening.take().unwrap();
    assert_eq!(ours.owned_attachment(&state, (11, 21)), Some(7));
    assert_eq!(ours.owned_attachment(&state, (11, 22)), None);
    state.attachments[0].id = 8;
    assert_eq!(ours.owned_attachment(&state, (11, 21)), None);
}

#[test]
fn desktop_waits_for_its_catalog_revision_and_invalidates_a_receipt_before_redrawing() {
    use crate::remote::{EmbeddedEvent, RemoteConfig};

    let remote = RemoteSession::new(
        RemoteConfig::profile(
            "test".into(),
            "Test".into(),
            "127.0.0.1:1".parse().unwrap(),
            Default::default(),
        ),
        Attempt(3),
        None,
        |_| {},
        |_, _| {},
        |_| {},
    );
    let directory = source();
    let id = directory.displays[0].display_id;
    let target = Target::Display(id);
    // Window and display IDs belong to distinct namespaces.
    assert_eq!(directory.windows[0].window_id, id);
    let grant = Grant::from_directory(&directory);
    let publish = |revision: u64, allowed: bool| {
        let mut directory = source();
        directory.displays[0].revision = revision;
        directory.remote_allowed = allowed;
        directory.attachments[0].id = 9;
        directory.attachments[0].target = anyremote_session::ViewTarget::Desktop { display_id: id };
        directory.selected_attachment = Some(9);
        remote
            .observer
            .event(EmbeddedEvent::Directory(Box::new(directory)));
    };
    let begin =
        |attachment| {
            remote.observer.observed.lock().unwrap().presentation.begin(
                target,
                attachment,
                Some(grant),
            )
        };
    let result = || {
        remote
            .observer
            .observed
            .lock()
            .unwrap()
            .presentation
            .result(Some(9))
    };
    let frame = |connection_id, revision, generation, state| {
        remote.observer.event(EmbeddedEvent::DisplayPresentation {
            session_id: 11,
            connection_id,
            attachment: 9,
            display_id: id,
            revision,
            generation,
            state,
        })
    };
    let ready = || WindowPresentation::Ready { mapping_id: 7 };
    let receipt = |generation| PresentedView {
        target_id: target.token(Attempt(3), 11, 21),
        grant,
        attachment: 9,
        generation,
    };
    remote
        .observer
        .event(EmbeddedEvent::Directory(Box::new(directory)));
    let _changed = begin(None);

    // Host and selection responses can arrive after the picture. Neither an
    // application picture nor a display without its directory can complete this open.
    remote.observer.event(EmbeddedEvent::WindowPresentation {
        session_id: 11,
        connection_id: 21,
        attachment: 7,
        window_id: id,
        generation: 4,
        state: ready(),
    });
    frame(21, 1, 4, ready());
    assert!(remote.presented_target(&receipt(4)).is_none());
    publish(1, true);
    assert_eq!(
        remote.presented_target(&receipt(4)),
        Some(((11, 21), target))
    );

    frame(21, 1, 5, WindowPresentation::Pending);
    frame(21, 1, 4, ready());
    assert!(remote.presented_target(&receipt(4)).is_none());
    frame(21, 1, 5, ready());
    assert!(remote.presented_target(&receipt(5)).is_some());
    assert!(remote.presented_target(&receipt(4)).is_none());

    // A new monitor geometry invalidates the old picture even if the GUI
    // callback announcing Pending for that geometry is still queued.
    publish(2, true);
    assert!(remote.presented_target(&receipt(5)).is_none());
    frame(
        21,
        1,
        7,
        WindowPresentation::Failed("late old geometry".into()),
    );
    frame(22, 2, 6, ready());
    assert!(remote.presented_target(&receipt(6)).is_none());
    frame(21, 2, 6, ready());
    assert!(remote.presented_target(&receipt(6)).is_some());
    assert_eq!(result(), Some(Ok((9, 6))));
    let _again = begin(Some(9));
    assert_eq!(result(), Some(Ok((9, 6))));
    publish(2, false);
    assert!(remote.presented_target(&receipt(6)).is_none());
    assert!(result().unwrap().is_err());
}

#[test]
fn a_changed_selection_cannot_complete_a_desktop_open_or_release_a_preexisting_view() {
    let mut source = source();
    let display = source.displays[0].display_id;
    let grant = Grant::from_directory(&source);
    source.attachments[0].target = anyremote_session::ViewTarget::Desktop {
        display_id: display,
    };
    let mut state = super::super::Observation {
        allowed: true,
        connection: Some((11, 21)),
        attachments: source.attachments.clone(),
        ..Default::default()
    };
    state.launch.observe(&source);
    state.presentation.directory(&source, None, false, grant);
    let _watch = state
        .presentation
        .begin(Target::Display(display), Some(7), Some(grant));
    state.presentation.creating(Target::Display(display));
    source.selected_attachment = None;
    state.presentation.directory(&source, Some(7), false, grant);
    let result = state.presentation.result(None).unwrap().unwrap_err();
    assert!(result.contains("切换"));
    assert!(
        state
            .presentation
            .opening
            .as_ref()
            .unwrap()
            .owned_attachment(&state, (11, 21))
            .is_none()
    );

    let _again = state
        .presentation
        .begin(Target::Display(display), Some(7), Some(grant));
    source.displays.clear();
    state.presentation.directory(&source, None, false, grant);
    assert!(
        state
            .presentation
            .result(Some(7))
            .unwrap()
            .unwrap_err()
            .contains("远端桌面")
    );
}

#[test]
fn window_open_result_survives_healthy_post_ready_renegotiation() {
    let source = source();
    let window = Target::Window(source.windows[0].window_id);
    let mut frames = Observation::default();
    let _watch = frames.begin(window, Some(7), None);
    frames.directory(&source, None, false, Grant::from_directory(&source));
    frames.window_event(
        window,
        7,
        1,
        WindowPresentation::Ready { mapping_id: 1 },
        true,
    );
    assert_eq!(frames.result(Some(7)), Some(Ok((7, 1))));

    // An external move/snap (such as FancyZones on SW_SHOWNA) can immediately
    // start a second viewport negotiation before open_target finishes locking.
    frames.window_event(window, 7, 2, WindowPresentation::Pending, true);
    assert_eq!(frames.result(Some(7)), Some(Ok((7, 1))));
    assert!(frames.focusable(window, 7, 1));

    // A genuine failure still revokes readiness immediately.
    frames.window_event(
        window,
        7,
        2,
        WindowPresentation::Failed("viewport lost".into()),
        true,
    );
    assert!(frames.result(Some(7)).unwrap().is_err());
    assert!(!frames.focusable(window, 7, 1));
}
