use super::*;

fn base() -> Vec<OsString> {
    [
        "--nonce",
        &"a".repeat(64),
        "--host-pid",
        "100",
        "--host-created",
        "1000",
        "--host-image",
        r"C:\host.exe",
        "--role",
        "bootstrap",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

#[test]
fn roles_are_explicit_and_accept_no_general_launcher_arguments() {
    assert!(matches!(arguments(base()).unwrap().role, Role::Bootstrap));
    let mut owner = base();
    owner[9] = "owner".into();
    assert!(matches!(
        arguments(owner.clone()).unwrap().role,
        Role::Owner
    ));
    owner.extend([OsString::from("--role"), OsString::from("bootstrap")]);
    assert!(arguments(owner).is_err());
    let mut missing = base();
    missing.truncate(8);
    assert!(arguments(missing).is_err());
    let mut unknown = base();
    unknown[9] = "foreign".into();
    assert!(arguments(unknown).is_err());
    for extra in [
        vec!["--role", "foreign"],
        vec!["--bootstrap-pid", "200"],
        vec!["--executable", r"C:\foreign.exe"],
        vec!["--flags", "0"],
    ] {
        let mut args = base();
        args.extend(extra.into_iter().map(OsString::from));
        assert!(arguments(args).is_err());
    }
}

#[test]
fn zero_nonce_and_relative_or_incomplete_native_claims_fail() {
    let mut zero = base();
    zero[1] = "0".repeat(64).into();
    assert!(arguments(zero).is_err());
    let mut relative = base();
    relative[7] = "host.exe".into();
    assert!(arguments(relative).is_err());
    let mut truncated = base();
    truncated.pop();
    assert!(arguments(truncated).is_err());
}

#[test]
fn parked_preparation_is_explicit_and_bootstrap_only() {
    assert!(!arguments(base()).unwrap().coordinated);
    let mut coordinated = base();
    coordinated.extend(["--preparation".into(), "coordinated".into()]);
    assert!(arguments(coordinated.clone()).unwrap().coordinated);
    coordinated[9] = "owner".into();
    assert!(arguments(coordinated).is_err());
    for mode in ["standalone", "forever", ""] {
        let mut invalid = base();
        invalid.extend(["--preparation".into(), mode.into()]);
        assert!(arguments(invalid).is_err());
    }
}
