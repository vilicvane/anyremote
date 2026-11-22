use super::*;
use crate::core::Effect;
use anyremote_session::{
    Attachment, CleanupResult, ControlRequest, ErrorCode, Failure, InputDesktopState, RequestId,
    ViewTarget, WindowsSessionInfo, WindowsSessionState,
};

fn connected(connection: u64) -> ClientCore {
    let mut core = ClientCore::new(None);
    core.connect(1).unwrap();
    core.on_connected();
    core.connection_id = Some(connection);
    core.app_audio = true;
    core.server(
        ServerEvent::WindowsSessionChanged {
            status: WindowsSessionInfo {
                windows_session_id: 1,
                session_identity: "ab".repeat(32),
                generation: 1,
                revision: 1,
                state: WindowsSessionState::RemoteAllowed,
                reason: None,
                cleanup: CleanupResult::Complete,
            },
        },
        Instant::now(),
    )
    .unwrap();
    core.input_desktop = Some((1, InputDesktopState::DefaultActive));
    core.desktop_ready_revision = Some(1);
    core.take_effects();
    core
}

fn select(core: &mut ClientCore, attachment: u64) {
    core.attachment = Some(Attachment {
        id: attachment,
        connection_id: core.connection_id.unwrap(),
        target: ViewTarget::Window {
            app_id: attachment,
            window_id: attachment,
        },
    });
}

fn sync(output: &mut Output, core: &mut ClientCore) -> Vec<ControlRequest> {
    output.sync(core).unwrap();
    core.take_effects()
        .into_iter()
        .filter_map(|e| match e {
            Effect::Control(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn only(output: &mut Output, core: &mut ClientCore, expected: Command) -> RequestId {
    let [c]: [ControlRequest; 1] = sync(output, core).try_into().unwrap();
    assert_eq!(c.command, expected);
    c.id
}

fn start(attachment: u64) -> Command {
    Command::StartAppAudio {
        attachment,
        profile: AudioProfile::Pcm,
    }
}

fn stop(b: Binding) -> Command {
    Command::StopAppAudio {
        attachment: b.attachment,
        generation: b.generation,
    }
}

fn started(request_id: RequestId, b: Binding, profile: AudioProfile) -> ServerEvent {
    ServerEvent::AppAudioStarted {
        request_id,
        attachment: b.attachment,
        generation: b.generation,
        profile,
    }
}

fn stopped(request_id: Option<RequestId>, b: Binding) -> ServerEvent {
    ServerEvent::AppAudioStopped {
        request_id,
        attachment: b.attachment,
        generation: b.generation,
        reason: None,
    }
}

fn failed(request_id: RequestId, attachment: u64) -> ServerEvent {
    ServerEvent::Error {
        request_id,
        attachment: Some(attachment),
        error: Failure {
            code: ErrorCode::Platform,
            message: "fixture error".into(),
        },
    }
}

const A: Binding = Binding {
    attachment: 3,
    generation: 8,
};

#[test]
fn switch_silences_the_old_sink_and_waits_for_its_native_end_before_starting_the_latest_app() {
    let mut core = connected(7);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    only(&mut output, &mut core, start(A.attachment));
    // Exercise the production device queue without opening a machine speaker.
    let stream = Arc::new(Stream {
        binding: A,
        output: Playback::new().unwrap(),
        profile: AudioProfile::Pcm,
        decoder: Mutex::new(
            AppDecoder::new(A.attachment, A.generation, AudioProfile::Pcm).unwrap(),
        ),
        wake: Arc::new(|| {}),
        error: Default::default(),
    });
    output.receiver.replace(Some(stream.clone()));
    output.route = Route::Active(A);
    stream.output.push(&[0; 4]).unwrap();
    select(&mut core, 4);
    let stopping = only(&mut output, &mut core, stop(A));
    assert!(stream.output.push(&[0; 4]).is_err());
    assert!(output.diagnostic().is_null());
    select(&mut core, 5);
    for irrelevant in [
        stopped(Some(stopping), Binding { attachment: 4, ..A }),
        stopped(Some(stopping), Binding { generation: 9, ..A }),
        stopped(Some(RequestId::new(999).unwrap()), A),
        failed(stopping, A.attachment),
    ] {
        output.server(&irrelevant);
        assert!(sync(&mut output, &mut core).is_empty());
    }
    output.server(&stopped(None, A));
    only(&mut output, &mut core, start(5));
    output.server(&stopped(Some(stopping), A));
    assert!(sync(&mut output, &mut core).is_empty());
}

#[test]
fn superseded_start_is_held_until_denied_or_its_exact_late_generation_stops() {
    for admitted in [false, true] {
        let mut core = connected(1);
        let mut output = Output::new(Arc::new(|| {}));
        select(&mut core, A.attachment);
        let starting = only(&mut output, &mut core, start(A.attachment));
        select(&mut core, 5);
        assert!(sync(&mut output, &mut core).is_empty());
        output.server(&started(
            starting,
            Binding { attachment: 5, ..A },
            AudioProfile::Pcm,
        ));
        assert!(sync(&mut output, &mut core).is_empty());
        if admitted {
            output.server(&started(starting, A, AudioProfile::Pcm));
            assert!(output.worker.is_none());
            let stopping = only(&mut output, &mut core, stop(A));
            assert!(sync(&mut output, &mut core).is_empty());
            output.server(&stopped(Some(stopping), A));
        } else {
            output.server(&failed(starting, A.attachment));
        }
        only(&mut output, &mut core, start(5));
    }
}

#[test]
fn reselecting_the_same_app_does_not_inherit_its_previous_start_result() {
    for admitted in [false, true] {
        let mut core = connected(1);
        let mut output = Output::new(Arc::new(|| {}));
        select(&mut core, A.attachment);
        let previous = only(&mut output, &mut core, start(A.attachment));
        select(&mut core, 5);
        assert!(sync(&mut output, &mut core).is_empty());
        select(&mut core, A.attachment);
        assert!(sync(&mut output, &mut core).is_empty());

        if admitted {
            output.server(&started(previous, A, AudioProfile::Pcm));
            assert!(
                output.worker.is_none(),
                "superseded audio reached the device"
            );
            let stopping = only(&mut output, &mut core, stop(A));
            output.server(&stopped(Some(stopping), A));
        } else {
            output.server(&failed(previous, A.attachment));
        }

        let current = only(&mut output, &mut core, start(A.attachment));
        assert_ne!(previous, current);
        output.server(&failed(current, A.attachment));
        assert!(sync(&mut output, &mut core).is_empty());
    }
}

#[test]
fn revoked_failed_and_misnegotiated_routes_are_not_restarted_on_every_sync() {
    for outcome in 0..3 {
        let mut core = connected(1);
        let mut output = Output::new(Arc::new(|| {}));
        select(&mut core, A.attachment);
        let opening = only(&mut output, &mut core, start(A.attachment));
        match outcome {
            0 => output.server(&failed(opening, A.attachment)),
            1 => {
                output.route = Route::Active(A);
                output.server(&stopped(None, A));
            }
            _ => {
                output.server(&started(opening, A, AudioProfile::Opus10));
                let stopping = only(&mut output, &mut core, stop(A));
                output.server(&stopped(Some(stopping), A));
            }
        }
        assert!(output.worker.is_none());
        assert!(sync(&mut output, &mut core).is_empty());
        select(&mut core, 4);
        only(&mut output, &mut core, start(4));
    }
}

#[test]
fn disconnect_retires_the_barrier_without_sending_a_stop_to_a_new_connection() {
    let mut core = connected(5);
    let mut output = Output::new(Arc::new(|| {}));
    select(&mut core, A.attachment);
    let old = only(&mut output, &mut core, start(A.attachment));
    output.route = Route::Active(A);
    select(&mut core, 4);
    only(&mut output, &mut core, stop(A));
    core.on_disconnected("test").unwrap();
    assert!(sync(&mut output, &mut core).is_empty());
    output.server(&started(old, A, AudioProfile::Pcm));
    assert!(output.worker.is_none());
    core = connected(6);
    select(&mut core, 4);
    only(&mut output, &mut core, start(4));
    output.server(&stopped(None, A));
    assert!(sync(&mut output, &mut core).is_empty());
}

#[test]
fn pending_view_selection_stops_old_sound_before_the_host_acknowledges_selection() {
    use crate::core::ViewAction;
    let mut core = connected(1);
    let mut output = Output::new(Arc::new(|| {}));
    for attachment in [5, A.attachment] {
        select(&mut core, attachment);
        core.retained
            .insert(attachment, core.attachment.clone().unwrap());
    }
    only(&mut output, &mut core, start(A.attachment));
    output.route = Route::Active(A);
    core.request_native_view(ViewAction::Select(5), Instant::now())
        .unwrap();
    let select_request = core
        .take_effects()
        .into_iter()
        .find_map(|e| match e {
            Effect::Control(c) if c.command == (Command::SelectView { attachment: 5 }) => {
                Some(c.id)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(core.attachment.as_ref().unwrap().id, A.attachment);
    let stopping = only(&mut output, &mut core, stop(A));
    core.server(
        ServerEvent::ViewSelected {
            request_id: select_request,
            attachment: 5,
        },
        Instant::now(),
    )
    .unwrap();
    assert!(sync(&mut output, &mut core).is_empty());
    output.server(&stopped(Some(stopping), A));
    only(&mut output, &mut core, start(5));
}
