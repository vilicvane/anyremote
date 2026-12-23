use anyremote_session::{
    AppInfo, AppState, Command, ControlRequest, LauncherInfo, RequestId, ServerEvent,
    validate_application_query, validate_executable_path,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_value};

// First-batch v4 reader: launcher_icons exists, these two capabilities do not.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum PreviousEvent {
    Launchers {
        request_id: RequestId,
        launchers: Vec<LauncherInfo>,
        #[serde(default, skip_serializing_if = "is_false")]
        launcher_icons: bool,
    },
}

fn is_false(value: &bool) -> bool {
    !value
}

fn id() -> RequestId {
    RequestId::new(23).unwrap()
}

fn request(command: Command) -> ControlRequest {
    ControlRequest { id: id(), command }
}

fn catalog() -> Value {
    json!({"Launchers":{"request_id":23,"launchers":[],"launcher_icons":true}})
}

fn results(count: usize) -> ServerEvent {
    ServerEvent::ApplicationSearchResults {
        request_id: id(),
        applications: (0..count)
            .map(|index| LauncherInfo {
                id: format!("application-{index}"),
                label: format!("Application {index}"),
            })
            .collect(),
        truncated: false,
    }
}

#[test]
fn discovery_capabilities_default_false_without_changing_older_catalogs() {
    let event: ServerEvent = from_value(catalog()).unwrap();
    event.validate().unwrap();
    assert!(matches!(
        event,
        ServerEvent::Launchers {
            app_search: false,
            launch_by_path: false,
            ..
        }
    ));
    assert_eq!(to_value(event).unwrap(), catalog());
    let previous: PreviousEvent = from_value(catalog()).unwrap();
    for search in [false, true] {
        for launch in [false, true] {
            let mut value = catalog();
            value["Launchers"]["app_search"] = json!(search);
            value["Launchers"]["launch_by_path"] = json!(launch);
            let event: ServerEvent = from_value(value).unwrap();
            event.validate().unwrap();
            let encoded = to_value(event).unwrap();
            assert_eq!(encoded["Launchers"].get("app_search").is_some(), search);
            assert_eq!(encoded["Launchers"].get("launch_by_path").is_some(), launch);
            assert_eq!(from_value::<PreviousEvent>(encoded).unwrap(), previous);
        }
    }
    for field in ["app_search", "launch_by_path"] {
        for invalid in [Value::Null, json!(1), json!("true")] {
            let mut value = catalog();
            value["Launchers"][field] = invalid;
            assert!(from_value::<ServerEvent>(value).is_err());
        }
    }
}

#[test]
fn query_limits_are_raw_utf8_bytes_and_trim_only_tests_nonempty() {
    for (query, valid) in [
        ("Editor".to_owned(), true),
        ("  Editor  ".to_owned(), true),
        ("é".repeat(64), true),
        ("a".repeat(128), true),
        ("é".repeat(65), false),
        (format!(" {}", "a".repeat(128)), false),
        (String::new(), false),
        (" \t\r\n\u{2003}".to_owned(), false),
        ("editor\0other".to_owned(), false),
    ] {
        assert_eq!(validate_application_query(&query).is_ok(), valid);
        let original = query.clone();
        let request = request(Command::SearchApplications { query });
        assert_eq!(request.validate().is_ok(), valid);
        assert_eq!(
            to_value(&request).unwrap()["command"]["SearchApplications"]["query"],
            original
        );
        assert_eq!(
            from_value::<ControlRequest>(to_value(&request).unwrap()).unwrap(),
            request
        );
    }
}

#[test]
fn executable_paths_remain_literal_and_are_never_parsed_as_command_lines() {
    for path in [
        r"C:\Editor.exe",
        r"C:\O'Brien\App.exe",
        r"z:\Program Files\Editor.EXE",
        r"D:\工具箱\启动器.exe",
        r"C:\a&b\x (copy).exe",
        r"C:\literal%name%\editor.exe",
        r"C:\COM10\editor.exe",
    ] {
        validate_executable_path(path).unwrap();
        let request = request(Command::LaunchExecutable {
            workspace: None,
            path: path.into(),
        });
        request.validate().unwrap();
        let wire = to_value(&request).unwrap();
        assert_eq!(wire["command"]["LaunchExecutable"]["path"], path);
        assert_eq!(from_value::<ControlRequest>(wire).unwrap(), request);
    }
    for path in [
        "",
        "editor.exe",
        r"C:editor.exe",
        r"\editor.exe",
        r"\\server\share\editor.exe",
        r"\\?\C:\editor.exe",
        r"\\.\C:\editor.exe",
        r"\??\C:\editor.exe",
        r"C:\editor.exe:stream",
        r"C:\editor.exe:stream.exe",
        r"C:\editor.exe --flag",
        "\"C:\\editor.exe\"",
        "'C:\\editor.exe'",
        "C:\\editor\0.exe",
        "C:\\editor\n.exe",
        r"C:/editor.exe",
        r"C:\a\\editor.exe",
        r"C:\a\..\editor.exe",
        r"C:\.\editor.exe",
        r"C:\a.\editor.exe",
        r"C:\a \editor.exe",
        r"C:\editor.exe ",
        r"C:\editor.exe.",
        r"C:\*.exe",
        r"C:\?.exe",
        r"C:\a|b.exe",
        r"C:\a<b.exe",
        r"C:\a>b.exe",
        r"C:\editor.com",
        r"C:\editor.exe\",
        r"C:\CON.exe",
        r"C:\NUL.txt\editor.exe",
        r"C:\lpt9\editor.exe",
        r"C:\COM¹.exe",
        r"C:\LPT².txt\editor.exe",
    ] {
        assert!(
            validate_executable_path(path).is_err(),
            "unexpected path: {path:?}"
        );
        let request = request(Command::LaunchExecutable {
            workspace: None,
            path: path.into(),
        });
        assert!(request.validate().is_err(), "unexpected request: {path:?}");
    }
}

#[test]
fn executable_length_counts_utf16_including_the_terminator() {
    // Every component is small; the boundary is total path length, not a long basename.
    let maximum = format!("C:\\{}a.exe", "a\\".repeat(16379));
    assert_eq!(maximum.encode_utf16().count(), 32766);
    validate_executable_path(&maximum).unwrap();
    let too_long = maximum.replacen("a.exe", "aa.exe", 1);
    assert_eq!(too_long.encode_utf16().count(), 32767);
    assert!(validate_executable_path(&too_long).is_err());
    let surrogate_pair = maximum.replacen("a.exe", "🙂.exe", 1);
    assert_eq!(surrogate_pair.encode_utf16().count(), 32767);
    assert!(validate_executable_path(&surrogate_pair).is_err());
    let within = maximum.replacen("a\\", "🙂", 1);
    assert_eq!(within.encode_utf16().count(), 32766);
    assert!(within.len() > 32767);
    validate_executable_path(&within).unwrap();
}

#[test]
fn search_replies_are_bounded_unique_catalogs_with_nonzero_correlation() {
    for count in [0, 1, 32] {
        for truncated in [false, true] {
            let mut event = results(count);
            if let ServerEvent::ApplicationSearchResults {
                truncated: value, ..
            } = &mut event
            {
                *value = truncated;
            }
            event.validate().unwrap();
            assert_eq!(event.request_id(), Some(id()));
            let wire = to_value(&event).unwrap();
            assert_eq!(from_value::<ServerEvent>(wire.clone()).unwrap(), event);
            assert!(from_value::<PreviousEvent>(wire.clone()).is_err());
            let mut zero = wire;
            zero["ApplicationSearchResults"]["request_id"] = json!(0);
            assert!(from_value::<ServerEvent>(zero).is_err());
        }
    }
    assert!(results(33).validate().is_err());
    let mut duplicate = results(2);
    if let ServerEvent::ApplicationSearchResults { applications, .. } = &mut duplicate {
        applications[1].id = applications[0].id.clone();
    }
    assert!(duplicate.validate().is_err());
    for (field, invalid) in [
        ("id", "C:\\editor.exe"),
        ("label", ""),
        ("label", "bad\0label"),
    ] {
        let mut wire = to_value(results(1)).unwrap();
        wire["ApplicationSearchResults"]["applications"][0][field] = json!(invalid);
        assert!(from_value::<ServerEvent>(wire).unwrap().validate().is_err());
    }
}

#[test]
fn path_launch_uses_the_existing_app_launched_reply() {
    let request = request(Command::LaunchExecutable {
        workspace: None,
        path: r"C:\Tools\Editor.exe".into(),
    });
    request.validate().unwrap();
    let reply = ServerEvent::AppLaunched {
        request_id: request.id,
        app: AppInfo {
            app_id: 5,
            launcher_id: None,
            label: "Editor".into(),
            process_id: Some(234),
            state: AppState::Starting,
        },
        workspace_origin: [0, 0],
    };
    reply.validate().unwrap();
    assert_eq!(reply.request_id(), Some(request.id));
    assert_eq!(
        from_value::<ServerEvent>(to_value(&reply).unwrap()).unwrap(),
        reply
    );
}

#[test]
fn command_diagnostics_redact_query_and_path_without_changing_existing_commands() {
    for command in [
        Command::LaunchExecutable {
            workspace: None,
            path: r"C:\Private\Example.exe".into(),
        },
        Command::SearchApplications {
            query: "private query".into(),
        },
    ] {
        let value = command.diagnostic().to_string();
        assert!(!value.contains("Private"));
        assert!(!value.contains("Example"));
        assert!(!value.contains("private query"));
        assert!(value.contains("redacted"));
    }
    for command in [
        Command::ListLaunchers,
        Command::ReadLauncherIcon {
            launcher_id: "editor".into(),
        },
        Command::Activate { attachment: 4 },
    ] {
        assert_eq!(command.diagnostic(), to_value(command).unwrap());
    }
}

#[test]
fn first_launch_can_carry_the_complete_workspace_before_any_attachment() {
    let display = json!({"monitors":[{"bounds":[0,0,3840,2160],"work":[0,0,3840,2064],"dpi":192}],"anchor_origin":[0,0]});
    for (kind, mut fields) in [
        ("LaunchApp", json!({"launcher_id":"terminal"})),
        ("LaunchExecutable", json!({"path":r"C:\Apps\Terminal.exe"})),
    ] {
        for workspace in [
            None,
            Some(display.clone()),
            Some(json!({"monitors":[],"anchor_origin":[0,0]})),
        ] {
            if let Some(w) = workspace.as_ref() {
                fields["workspace"] = w.clone();
            }
            let wire = json!({"id":23,"command":{(kind):fields}});
            let req: ControlRequest = from_value(wire.clone()).unwrap();
            assert_eq!(
                req.validate().is_ok(),
                workspace.as_ref().is_none_or(|w| w == &display)
            );
            assert_eq!(to_value(req).unwrap(), wire);
        }
    }
}
