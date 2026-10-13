use anyremote_debug_client::{
    commands::{self, Command},
    mapping::image_point,
};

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
