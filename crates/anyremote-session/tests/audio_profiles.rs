use anyremote_session::{Command, ServerEvent, audio::AudioProfile};
use serde_json::{from_value, json, to_value};

#[test]
fn old_v4_peers_select_pcm_with_their_original_control_fields() {
    let command = json!({"StartAppAudio":{"attachment":7}});
    let parsed: Command = from_value(command.clone()).unwrap();
    assert!(matches!(
        parsed,
        Command::StartAppAudio {
            profile: AudioProfile::Pcm,
            ..
        }
    ));
    assert_eq!(to_value(parsed).unwrap(), command);
    let started = json!({"AppAudioStarted":{"request_id":1,"attachment":7,"generation":2}});
    let parsed: ServerEvent = from_value(started.clone()).unwrap();
    assert!(matches!(
        parsed,
        ServerEvent::AppAudioStarted {
            profile: AudioProfile::Pcm,
            ..
        }
    ));
    assert_eq!(to_value(parsed).unwrap(), started);
    let welcome: ServerEvent = from_value(
        json!({"Welcome":{"version":4,"session_id":1,"connection_id":1,
        "clipboard_exchange":false,"app_audio":true,"microphone":false}}),
    )
    .unwrap();
    assert!(matches!(
        welcome,
        ServerEvent::Welcome {
            app_audio_opus10: false,
            ..
        }
    ));
}
