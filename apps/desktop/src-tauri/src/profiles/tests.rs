use super::*;
use std::sync::{Arc, Barrier};

fn draft(path: &Path, address: &str) -> ProfileDraft {
    ProfileDraft {
        name: "  测试工作站  ".into(),
        address: address.into(),
        identity_path: path.into(),
        auto_connect: true,
        allow_microphone: true,
        appearance: None,
    }
}

#[test]
fn stored_profiles_round_trip_without_reading_or_copying_the_identity() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("app-config");
    let identity = temp.path().join("身份.JSON");
    fs::write(&identity, "secret fixture sentinel").unwrap();
    let store = ProfileStore::new(dir.clone());
    assert!(store.list().unwrap().is_empty());
    assert!(!dir.exists());

    let profile = store
        .save(None, draft(&identity, " [::1]:8443 "), |_| Ok(()))
        .unwrap();
    assert_eq!(profile.name, "测试工作站");
    assert_eq!(profile.address.to_string(), "[::1]:8443");
    let raw = fs::read_to_string(dir.join("profiles.json")).unwrap();
    assert!(!raw.contains("secret fixture sentinel"));

    let loaded = ProfileStore::new(dir);
    assert_eq!(loaded.list().unwrap(), std::slice::from_ref(&profile));
    fs::remove_file(&identity).unwrap();
    let mut update = draft(&identity, "[::1]:8443");
    update.name = "离线工作站".into();
    update.auto_connect = false;
    let updated = loaded.save(Some(&profile.id), update, |_| Ok(())).unwrap();
    assert_eq!(updated.id, profile.id);
    assert_eq!(loaded.list().unwrap(), [updated]);
    loaded.remove(&profile.id).unwrap();
    assert!(loaded.list().unwrap().is_empty());
}

#[test]
fn new_profiles_auto_connect_by_default() {
    let input = serde_json::json!({
        "name": "Workstation",
        "address": "127.0.0.1:123",
        "identityPath": "client.json"
    });
    assert!(
        serde_json::from_value::<ProfileDraft>(input)
            .unwrap()
            .auto_connect
    );
}

#[test]
fn rejects_invalid_and_duplicate_profiles_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("config");
    let identity = temp.path().join("first.json");
    let second = temp.path().join("second.json");
    fs::write(&identity, "").unwrap();
    fs::write(&second, "").unwrap();
    let store = ProfileStore::new(dir.clone());
    let first = store
        .save(None, draft(&identity, "127.0.0.1:2350"), |_| Ok(()))
        .unwrap();
    let original = fs::read(dir.join("profiles.json")).unwrap();
    let alias = temp.path().join("alias.json");
    fs::hard_link(&identity, &alias).unwrap();
    assert!(
        store
            .save(None, draft(&alias, "127.0.0.1:2350"), |_| Ok(()))
            .is_err()
    );
    for address in ["", "127.0.0.1:0", "[::1]", "127.0.0.1:65536"] {
        assert!(
            store
                .save(None, draft(&identity, address), |_| Ok(()))
                .is_err()
        );
    }
    for path in [
        Path::new("relative.json"),
        &temp.path().join("missing.json"),
        temp.path(),
    ] {
        assert!(
            store
                .save(None, draft(path, "127.0.0.1:6"), |_| Ok(()))
                .is_err()
        );
    }
    assert!(store.remove("absent").is_err());
    assert!(
        store
            .save(Some("absent"), draft(&identity, "127.0.0.1:7"), |_| Ok(()))
            .is_err()
    );
    let veto = store.save(Some(&first.id), draft(&second, " [::1]:456 "), |updated| {
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.address.to_string(), "[::1]:456");
        Err("测试连接正在使用。".into())
    });
    assert_eq!(veto.unwrap_err(), "测试连接正在使用。");
    assert_eq!(fs::read(dir.join("profiles.json")).unwrap(), original);
    store
        .save(None, draft(&second, "127.0.0.1:2350"), |_| Ok(()))
        .unwrap();
    assert_eq!(store.list().unwrap().len(), 2);
}

#[test]
fn concurrent_creates_do_not_lose_updates_or_admit_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("identity.json");
    fs::write(&identity, "").unwrap();
    let store = Arc::new(ProfileStore::new(temp.path().join("config")));
    let barrier = Arc::new(Barrier::new(8));
    let success = std::thread::scope(|scope| {
        let joins: Vec<_> = (0..8)
            .map(|n| {
                let barrier = barrier.clone();
                let store = store.clone();
                let draft = draft(&identity, &format!("127.0.0.1:{}", 3440 + n % 4));
                scope.spawn(move || {
                    barrier.wait();
                    store.save(None, draft, |_| Ok(())).is_ok()
                })
            })
            .collect();
        joins
            .into_iter()
            .map(|job| job.join().unwrap())
            .filter(|ok| *ok)
            .count()
    });
    assert_eq!(success, 4);
    assert_eq!(store.list().unwrap().len(), 4);
}

#[test]
fn bad_config_is_reported_and_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("profiles.json");
    let wrong_data = br#"{"profiles":[{"name":"unfinished"}]}"#;
    fs::write(&path, wrong_data).unwrap();
    let store = ProfileStore::new(temp.path().into());
    assert!(store.list().is_err());
    assert!(
        store
            .save(None, draft(&path, "127.0.0.1:123"), |_| Ok(()))
            .is_err()
    );
    assert_eq!(fs::read(path).unwrap(), wrong_data);
}

#[test]
fn persisted_uuid_spelling_cannot_invalidate_the_launcher_directory() {
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("client.json");
    fs::write(&identity, "{}").unwrap();
    let store = ProfileStore::new(temp.path().into());
    let mut profile = store
        .save(None, draft(&identity, "127.0.0.1:123"), |_| Ok(()))
        .unwrap();
    let original_id = profile.id.clone();
    profile.id = format!("{{{}}}", original_id.to_uppercase());
    let config = temp.path().join("profiles.json");
    fs::write(
        &config,
        serde_json::to_vec(&SavedProfiles {
            profiles: vec![profile.clone()],
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(store.list().unwrap()[0].id, original_id);
    let mut duplicate = profile.clone();
    duplicate.id = original_id;
    fs::write(
        config,
        serde_json::to_vec(&SavedProfiles {
            profiles: vec![profile, duplicate],
        })
        .unwrap(),
    )
    .unwrap();
    assert!(store.list().is_err());
}

#[cfg(windows)]
#[test]
fn failed_replace_keeps_previous_file_and_cleans_up_temporary_file() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("identity.json");
    let config = temp.path().join("config");
    fs::write(&identity, "").unwrap();
    let store = ProfileStore::new(config.clone());
    let profile = store
        .save(None, draft(&identity, "127.0.0.1:123"), |_| Ok(()))
        .unwrap();

    let path = config.join("profiles.json");
    let before = fs::read(&path).unwrap();
    let lock = File::options()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    assert!(store.remove(&profile.id).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&config).unwrap().count(), 1);
    drop(lock);
    store.remove(&profile.id).unwrap();
}

#[test]
fn mapped_tray_icons_persist_across_reloads_and_profile_edits() {
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("client.json");
    fs::write(&identity, "{}").unwrap();
    let store = ProfileStore::new(temp.path().into());
    let profile = store
        .save(None, draft(&identity, "127.0.0.1:24946"), |_| Ok(()))
        .unwrap();
    assert!(profile.mapped_tray_icons.is_empty());

    assert!(
        store
            .set_mapped_tray_icons(
                &profile.id,
                vec![
                    "tray-b".into(),
                    "tray-a".into(),
                    "tray-a".into(),
                    " ".into()
                ],
            )
            .unwrap()
    );
    let reloaded = store.list().unwrap();
    assert_eq!(reloaded[0].mapped_tray_icons, vec!["tray-a", "tray-b"]);

    // Editing connection metadata preserves persisted tray mappings.
    let updated = store
        .save(
            Some(&profile.id),
            ProfileDraft {
                name: "Renamed".into(),
                ..draft(&identity, "127.0.0.1:24946")
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(updated.mapped_tray_icons, vec!["tray-a", "tray-b"]);
    assert_eq!(
        store.list().unwrap()[0].mapped_tray_icons,
        vec!["tray-a", "tray-b"]
    );
    // Unknown profile ID (e.g. temporary env connection) is a clean no-op.
    assert!(
        !store
            .set_mapped_tray_icons("missing-profile", vec!["tray-a".into()])
            .unwrap()
    );
}

#[test]
fn appearance_auto_assigns_distinct_colors_and_persists_custom_overrides() {
    let temp = tempfile::tempdir().unwrap();
    let id1 = temp.path().join("first.json");
    let id2 = temp.path().join("second.json");
    fs::write(&id1, "{}").unwrap();
    fs::write(&id2, "{}").unwrap();

    let store = ProfileStore::new(temp.path().join("cfg"));
    let first = store
        .save(None, draft(&id1, "127.0.0.1:24946"), |_| Ok(()))
        .unwrap();
    let second = store
        .save(None, draft(&id2, "127.0.0.1:47991"), |_| Ok(()))
        .unwrap();
    assert_eq!(first.appearance.color, "cobalt");
    assert_eq!(second.appearance.color, "emerald");
    assert_ne!(first.appearance.color, second.appearance.color);
    assert_eq!(first.appearance.icon, DEFAULT_REMOTE_ICON);

    let customized = store
        .save(
            Some(&second.id),
            ProfileDraft {
                appearance: Some(RemoteAppearance {
                    color: "#22AA66".into(),
                    icon: "terminal".into(),
                    custom_icon_path: Some(temp.path().join("legacy.png")),
                }),
                ..draft(&id2, "127.0.0.1:47991")
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(customized.appearance.color, "#22AA66");
    assert_eq!(customized.appearance.icon, DEFAULT_REMOTE_ICON);
    assert_eq!(customized.appearance.custom_icon_path, None);
}
