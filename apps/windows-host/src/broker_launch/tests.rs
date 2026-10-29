use super::*;
use windows::Win32::{
    Foundation::{HLOCAL, LocalFree},
    UI::Shell::CommandLineToArgvW,
};

#[test]
fn private_launch_arguments_roundtrip_through_the_native_parser() {
    let expected = [
        "helper.exe",
        "",
        "a b",
        "C:\\Program Files\\工具\\",
        "a\"b",
        "a\\\"b",
        "$()&`literal",
    ];
    let arguments: Vec<_> = expected.iter().map(OsString::from).collect();
    let line = command_line(&arguments).unwrap();
    let mut count = 0;
    // SAFETY: The complete UTF-16 command line is terminated and remains live.
    let parsed = unsafe { CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut count) };
    assert!(!parsed.is_null());
    // SAFETY: CommandLineToArgvW returned count valid string pointers in one allocation.
    let values = unsafe { std::slice::from_raw_parts(parsed, count as usize) };
    let actual: Vec<_> = values
        .iter()
        .map(|value| {
            // SAFETY: Each native parser result is a valid terminated UTF-16 string.
            unsafe { value.to_string().unwrap() }
        })
        .collect();
    // SAFETY: The parser allocation is no longer borrowed after values were copied.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(parsed.cast())));
    }
    assert_eq!(actual, expected);
}

#[test]
fn private_launch_rejects_nul_instead_of_truncating_an_argument() {
    assert!(command_line(&[OsString::from("before\0after")]).is_err());
}

#[test]
fn shell_spelling_removes_only_a_canonical_local_disk_prefix() {
    let normal = Path::new(r"C:\Program Files\工具\anyremote-windows-input-broker.exe");
    assert_eq!(shell_path(normal).unwrap(), normal);
    assert_eq!(
        shell_path(Path::new(
            r"\\?\C:\Program Files\工具\anyremote-windows-input-broker.exe"
        ))
        .unwrap(),
        normal
    );
    for ambiguous in [
        r"\\?\UNC\server\share\broker.exe",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\broker.exe",
        r"C:broker.exe",
        r"\\?\C:\trailing.\broker.exe",
        r"\\?\C:\trailing \broker.exe",
        r"\\?\C:\NUL.txt\broker.exe",
        r"\\?\C:\COM¹\broker.exe",
        r"\\?\C:\x/y\broker.exe",
        r"\\?\C:\x\..\broker.exe",
    ] {
        assert!(shell_path(Path::new(ambiguous)).is_err(), "{ambiguous}");
    }
}

#[tokio::test]
async fn start_owner_local_failures_are_unsent_but_a_write_failure_is_sticky() {
    use tokio::io::AsyncReadExt;
    #[derive(Clone, Copy)]
    struct RejectSerialization;
    impl serde::Serialize for RejectSerialization {
        fn serialize<S: serde::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("deliberate local encode failure"))
        }
    }
    let expired = bootstrap::Deadline::until_tick(bootstrap::tick_ms() + 100).unwrap();
    tokio::time::sleep(expired.remaining().unwrap() + Duration::from_millis(1)).await;
    for case in 0..3 {
        let supervision = Supervision::default();
        let (mut writer, mut reader) = tokio::io::duplex(128);
        let result = match case {
            0 => write_start_owner(&mut writer, &true, expired, None, &supervision).await,
            1 => {
                write_start_owner(
                    &mut writer,
                    &RejectSerialization,
                    bootstrap::Deadline::new(),
                    None,
                    &supervision,
                )
                .await
            }
            _ => {
                write_start_owner(
                    &mut writer,
                    &true,
                    bootstrap::Deadline::new(),
                    Some(0),
                    &supervision,
                )
                .await
            }
        };
        assert!(result.is_err());
        assert!(
            supervision.prehello_settled(),
            "local case {case} must not invent a child request"
        );
        drop(writer);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }
    let supervision = Supervision::default();
    let (mut writer, reader) = tokio::io::duplex(128);
    drop(reader);
    assert!(
        write_start_owner(
            &mut writer,
            &true,
            bootstrap::Deadline::new(),
            None,
            &supervision,
        )
        .await
        .is_err()
    );
    assert!(
        !supervision.prehello_settled(),
        "once writing begins a lost outcome remains unknown"
    );
}
