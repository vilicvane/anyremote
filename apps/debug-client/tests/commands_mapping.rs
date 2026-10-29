use anyremote_debug_client::{
    commands::{self, Command},
    mapping::image_point,
};

#[test]
fn explicit_release_preserves_the_request_id_and_reserves_zero_for_native_events() {
    let request = commands::parse(r#"{"id":73,"cmd":"release"}"#).unwrap();
    assert_eq!(request.id, 73);
    assert!(matches!(request.command, Command::Release));
    assert!(commands::parse(r#"{"id":0,"cmd":"release"}"#).is_err());
}

#[test]
fn app_and_local_return_commands_have_no_arbitrary_command_or_resume_entry() {
    assert!(
        matches!(commands::parse(r#"{"id":1,"cmd":"launch","launcher_id":"editor"}"#).unwrap().command, Command::Launch { launcher_id } if launcher_id == "editor")
    );
    assert!(matches!(
        commands::parse(r#"{"id":2,"cmd":"close-app","app_id":8}"#)
            .unwrap()
            .command,
        Command::CloseApp { app_id: 8 }
    ));
    assert!(matches!(
        commands::parse(r#"{"id":3,"cmd":"return-local","expected_revision":7}"#)
            .unwrap()
            .command,
        Command::ReturnLocal {
            expected_revision: 7
        }
    ));
    assert!(
        commands::parse(
            r#"{"id":4,"cmd":"launch","launcher_id":"editor","command":"arbitrary.exe"}"#
        )
        .is_err()
    );
    assert!(commands::parse(r#"{"id":5,"cmd":"resume-session"}"#).is_err());
}

#[test]
fn native_metadata_is_lossless_and_bad_commands_are_rejected() {
    let request = commands::parse(
        r#"{"id":7,"cmd":"key","message":260,"virtual_key":18,"lparam":3778543617}"#,
    )
    .unwrap();
    assert!(matches!(
        request.command,
        Command::Key {
            message: 260,
            virtual_key: 18,
            lparam: 3778543617
        }
    ));
    assert!(commands::parse(r#"{"id":0,"cmd":"state"}"#).is_err());
    assert!(commands::parse(r#"{"id":1,"cmd":"resize","size":[1,2],"typo":true}"#).is_err());
}

#[test]
fn text_debug_requests_preserve_explicit_generation_and_utf16_transactions() {
    let request = commands::parse(r#"{"id":4,"cmd":"text-apply","generation":12,"operation":{"kind":"insert","context":7,"transaction":8,"text":[55357,56832]}}"#).unwrap();
    let Command::TextApply {
        generation,
        operation,
    } = request.command
    else {
        panic!("expected text operation")
    };
    assert_eq!(generation, 12);
    assert_eq!(
        operation,
        anyremote_text::Operation::Insert {
            context: 7,
            transaction: 8,
            text: vec![55357, 56832]
        }
    );
    operation.validate().unwrap();
    assert!(matches!(
        commands::parse(r#"{"id":5,"cmd":"text-close","generation":12}"#)
            .unwrap()
            .command,
        Command::TextClose { generation: 12 }
    ));
    assert!(
        commands::parse(
            r#"{"id":6,"cmd":"text-apply","generation":12,"operation":{"kind":"paste"}}"#
        )
        .is_err()
    );
}

#[test]
fn pixel_centers_survive_identity_scaling_and_reject_outside_viewer() {
    for x in 0..641 {
        assert_eq!(
            image_point([x, 360], [641, 361], [641, 361]),
            Some([x, 360])
        );
    }
    assert_eq!(image_point([0, 0], [1282, 722], [641, 361]), Some([0, 0]));
    assert_eq!(
        image_point([1281, 721], [1282, 722], [641, 361]),
        Some([640, 360])
    );
    assert_eq!(image_point([-1, 0], [641, 361], [641, 361]), None);
    assert_eq!(image_point([641, 0], [641, 361], [641, 361]), None);
    assert_eq!(image_point([0, 0], [0, 1], [641, 361]), None);
}
