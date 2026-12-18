use super::*;

fn quoted(argument: &str) -> String {
    let mut output = Vec::new();
    quote_argument(&mut output, &argument.encode_utf16().collect::<Vec<_>>()).unwrap();
    String::from_utf16(&output).unwrap()
}
#[test]
fn command_arguments_preserve_quotes_backslashes_empty_and_unicode() {
    assert_eq!(quoted(""), "\"\"");
    assert_eq!(quoted("a b"), "\"a b\"");
    assert_eq!(quoted("中文🙂"), "\"中文🙂\"");
    assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
    assert_eq!(quoted("C:\\with space\\"), "\"C:\\with space\\\\\"");
    assert_eq!(quoted("\\\""), "\"\\\\\\\"\"");
}
#[test]
fn nul_and_oversized_command_lines_are_rejected_before_dispatch() {
    assert!(quote_argument(&mut Vec::new(), &[0]).is_err());
    let mut options = LaunchOptions::new(r"C:\Program Files\Example\app.exe");
    options.args.push(OsString::from("a".repeat(32_767)));
    assert!(command_line(&options).is_err());
}
#[test]
fn argv_zero_is_explicit_and_all_arguments_are_quoted() {
    let mut options = LaunchOptions::new(r"C:\Program Files\Example\app.exe");
    options.args = vec!["".into(), "two words".into()];
    let command = command_line(&options).unwrap();
    assert_eq!(command.last(), Some(&0));
    assert_eq!(
        String::from_utf16(&command[..command.len() - 1]).unwrap(),
        "\"C:\\Program Files\\Example\\app.exe\" \"\" \"two words\""
    );
}

#[test]
fn default_launch_refuses_elevation_and_above_medium_integrity_independently() {
    let options = LaunchOptions::new(r"C:\Windows\System32\example.exe");
    assert_eq!(options.token_policy, TokenPolicy::RequireNonElevated);
    for (elevated, ui_access, integrity_rid) in [
        (true, false, 0x1000),
        (true, false, 0x2000),
        (false, true, 0x2000),
        (false, false, 0x2100),
        (false, false, 0x3000),
        (false, true, 0x3010),
        (false, false, 0x4000),
        (true, false, 0x3000),
    ] {
        let error = check_token_permissions(
            TokenPermissions {
                elevated,
                ui_access,
                integrity_rid,
            },
            options.token_policy,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            Error::TokenPolicyViolation {
                policy: TokenPolicy::RequireNonElevated,
                elevated: actual_elevated,
                integrity_rid: actual_rid,
            } if actual_elevated == elevated && actual_rid == integrity_rid
        ));
    }
}

#[test]
fn non_elevated_uiaccess_requires_exact_non_elevated_uiaccess_label() {
    assert!(
        check_token_permissions(
            TokenPermissions {
                elevated: false,
                ui_access: true,
                integrity_rid: 0x3010,
            },
            TokenPolicy::RequireNonElevatedUiAccess,
        )
        .is_ok()
    );
    for (elevated, ui_access, integrity_rid) in [
        (false, false, 0x2000),
        (false, true, 0x2000),
        (false, false, 0x3010),
        (true, true, 0x3010),
        (false, true, 0x3000),
        (false, true, 0x4000),
    ] {
        assert!(
            check_token_permissions(
                TokenPermissions {
                    elevated,
                    ui_access,
                    integrity_rid,
                },
                TokenPolicy::RequireNonElevatedUiAccess,
            )
            .is_err()
        );
    }
}

#[test]
fn lower_integrity_is_allowed_but_raw_primary_requires_explicit_opt_in() {
    for integrity_rid in [0, 0x1000, 0x2000] {
        assert!(
            check_token_permissions(
                TokenPermissions {
                    elevated: false,
                    ui_access: false,
                    integrity_rid
                },
                TokenPolicy::RequireNonElevated,
            )
            .is_ok()
        );
    }
    assert!(
        check_token_permissions(
            TokenPermissions {
                elevated: true,
                ui_access: false,
                integrity_rid: 0x4000
            },
            TokenPolicy::SessionPrimary,
        )
        .is_ok()
    );
}

#[test]
fn native_token_query_is_read_only_and_invalid_handle_is_not_policy_success() {
    let token = native::current_token().unwrap();
    let before = token_permissions(native::handle(&token)).unwrap();
    validate_token_policy(native::handle(&token), TokenPolicy::SessionPrimary).unwrap();
    let result = validate_token_policy(native::handle(&token), TokenPolicy::RequireNonElevated);
    assert_eq!(
        result.is_ok(),
        !before.elevated && !before.ui_access && before.integrity_rid <= 0x2000
    );
    assert_eq!(token_permissions(native::handle(&token)).unwrap(), before);
    assert!(matches!(
        validate_token_policy(HANDLE::default(), TokenPolicy::SessionPrimary),
        Err(Error::Native { source, .. }) if source.code().is_err()
    ));
}
