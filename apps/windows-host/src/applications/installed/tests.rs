//! No application launch, HWND, UI or live Start Menu modification. Native
//! fixtures use a unique ordinary directory and an unrelated private HKCU key.
use super::*;
use std::{os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::System::{Com::*, Registry::*},
    core::{Interface, PCWSTR},
};

// Both namespaces outlive a test invocation after an interrupted run. A fresh
// GUID also keeps concurrent fixtures distinct on the same Windows clock tick.
fn fixture_id() -> u128 {
    // SAFETY: CoCreateGuid writes only the GUID returned by the binding.
    unsafe { CoCreateGuid() }.unwrap().to_u128()
}

struct Files(PathBuf);
impl Files {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("anyremote-discovery-{:032x}", fixture_id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn executable(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        // Directory discovery validates metadata, not executable contents; this
        // inert file is never launched or loaded as code by any fixture.
        std::fs::write(&path, b"not executed").unwrap();
        path
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        for entry in std::fs::read_dir(&self.0).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        std::fs::remove_dir(&self.0).unwrap();
    }
}
fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

struct RegistryFixture {
    path: Vec<u16>,
    key: HKEY,
}
impl RegistryFixture {
    fn new() -> Self {
        let text = format!("Software\\AnyRemoteTests\\Installed-{:032x}", fixture_id());
        let path = wide(text.as_ref());
        let mut key = HKEY::default();
        let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
        // SAFETY: creates a unique test key, never touches registered App Paths.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                Some(&mut disposition),
            )
            .ok()
            .unwrap();
        }
        assert_eq!(disposition, REG_CREATED_NEW_KEY);
        Self { path, key }
    }
    fn value(&self, name: &str, text: &str, kind: REG_VALUE_TYPE) {
        let name = wide(name.as_ref());
        let mut key = HKEY::default();
        let data: Vec<u8> = text
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        // SAFETY: fixture-owned key/name, explicit bytes; close the new handle.
        unsafe {
            RegCreateKeyExW(
                self.key,
                PCWSTR(name.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
            .ok()
            .unwrap();
            RegSetValueExW(key, PCWSTR::null(), None, kind, Some(&data))
                .ok()
                .unwrap();
            RegCloseKey(key).ok().unwrap();
        }
    }
}
impl Drop for RegistryFixture {
    fn drop(&mut self) {
        // SAFETY: remove only this unique test subtree, not the shared parent.
        unsafe {
            RegCloseKey(self.key).ok().unwrap();
            RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(self.path.as_ptr()))
                .ok()
                .unwrap();
        }
    }
}

#[test]
fn native_app_paths_values_are_exact_bounded_and_stable() {
    let files = Files::new();
    let executable = files.executable("registered.exe");
    let registry = RegistryFixture::new();
    registry.value(
        "Readable.exe",
        &format!("\"{}\"", executable.display()),
        REG_SZ,
    );
    registry.value(
        "arguments.exe",
        &format!("{} --unsafe-to-strip", executable.display()),
        REG_SZ,
    );
    let expanded = files.executable("expanded.exe");
    registry.value(
        "expanded.exe",
        &format!(
            "%TEMP%\\{}\\expanded.exe",
            files.0.file_name().unwrap().to_str().unwrap()
        ),
        REG_EXPAND_SZ,
    );
    registry.value(
        "unexpanded.exe",
        "%ANYREMOTE_DISCOVERY_UNDEFINED_ENVIRONMENT%\\source.exe",
        REG_EXPAND_SZ,
    );
    registry.value("relative.exe", "relative.exe", REG_SZ);
    let mut first = Scan::new(HashSet::new());
    registry::discover_test_key(&mut first, registry.key);
    let first = first.finish();
    let (matches, incomplete) = first.search("READABLE");
    assert!(!incomplete);
    assert_eq!(matches.len(), 1);
    assert_eq!(first.entries.len(), 2);
    let expanded_id = &first.search("expanded").0[0].id;
    assert_eq!(
        first.get(expanded_id).unwrap().target,
        LauncherTarget::Executable {
            executable: local::canonical(&expanded, false).unwrap(),
            arguments: Vec::new(),
            directory: None,
        }
    );
    let id = &matches[0].id;
    assert!(id.starts_with("installed-") && id.len() == 74 && id.is_ascii());
    let actual = first.get(id).unwrap();
    assert_eq!(
        actual.target,
        LauncherTarget::Executable {
            executable: local::canonical(&executable, false).unwrap(),
            arguments: Vec::new(),
            directory: None,
        }
    );
    let mut second = Scan::new(HashSet::new());
    registry::discover_test_key(&mut second, registry.key);
    assert_eq!(second.finish().search("Readable").0, matches);
    // Configured ID priority cannot redirect an advertised installed result.
    let mut blocked = Scan::new(HashSet::from([id.clone()]));
    registry::discover_test_key(&mut blocked, registry.key);
    let blocked = blocked.finish();
    assert!(blocked.search("Readable").0.is_empty());
    assert!(blocked.get(id).is_none());
}

fn shortcut(path: &Path, target: &Path, arguments: &str, directory: &Path) {
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    // SAFETY: fixture thread explicitly initialized COM; object only writes an
    // ordinary local shortcut to the inert fixture file, never executes it.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
        link.SetPath(PCWSTR(wide(target.as_os_str()).as_ptr()))
            .unwrap();
        link.SetArguments(PCWSTR(wide(arguments.as_ref()).as_ptr()))
            .unwrap();
        link.SetWorkingDirectory(PCWSTR(wide(directory.as_os_str()).as_ptr()))
            .unwrap();
        let persist: IPersistFile = link.cast().unwrap();
        persist
            .Save(PCWSTR(wide(path.as_os_str()).as_ptr()), true)
            .unwrap();
    }
}

#[test]
fn native_start_menu_links_keep_exact_target_and_refuse_argument_semantics() {
    std::thread::spawn(|| {
        let files = Files::new();
        let target = files.executable("source.exe");
        // SAFETY: fresh thread apartment, balanced after fixture COM creation.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        shortcut(&files.0.join("Friendly App.lnk"), &target, "", &files.0);
        shortcut(
            &files.0.join("Parameterized.lnk"),
            &target,
            "--profile important",
            &files.0,
        );
        shortcut(
            &files.0.join("Missing.lnk"),
            &files.0.join("absent.exe"),
            "",
            &files.0,
        );
        // SAFETY: all creation COM objects have been dropped on this same thread.
        unsafe {
            CoUninitialize();
        }
        let mut scan = Scan::new(HashSet::new());
        shortcuts::discover_test_directory(&mut scan, &files.0);
        let installed = scan.finish();
        let (matches, incomplete) = installed.search("friendly");
        assert!(!incomplete);
        assert_eq!(matches.len(), 1);
        assert_eq!(installed.entries.len(), 1);
        let entry = installed.get(&matches[0].id).unwrap();
        assert_eq!(
            entry.target,
            LauncherTarget::Executable {
                executable: local::canonical(&target, false).unwrap(),
                arguments: Vec::new(),
                directory: local::canonical(&files.0, true),
            }
        );
    })
    .join()
    .unwrap();
}

#[test]
fn queries_and_catalog_work_cannot_grow_the_snapshot() {
    let mut entries = BTreeMap::new();
    for index in 0..MAX_RESULTS + 1 {
        let id = format!("test-{index}");
        entries.insert(
            id.clone(),
            Launcher::executable(
                id,
                format!("App {index:03}"),
                PathBuf::from(r"C:\fixture.exe"),
                vec![],
                None,
            ),
        );
    }
    let installed = Installed::new(entries, BTreeMap::new(), HashSet::new(), false);
    assert_eq!(installed.search("").0.len(), MAX_RESULTS);
    assert!(installed.search("").1);
    assert_eq!(
        installed.search(&format!("App {MAX_RESULTS:03}")).0.len(),
        1
    );
    assert!(!installed.search("no matches").1);
    assert!(installed.search(&"x".repeat(129)).0.is_empty());
    assert!(installed.search("a\0b").0.is_empty());
    assert_eq!(installed.entries.len(), MAX_RESULTS + 1);
    let mut scan = Scan::new(HashSet::new());
    scan.remaining = 1;
    assert!(scan.step());
    assert!(!scan.step());
    assert!(scan.finish().search("missing").1);
    let mut scan = Scan::new(HashSet::new());
    scan.deadline = Instant::now();
    assert!(!scan.step());
    assert!(scan.finish().incomplete);
}

#[test]
fn local_paths_reject_resolution_or_command_syntax_before_io() {
    for path in [
        r"relative.exe",
        r"C:relative.exe",
        r"\\server\share\app.exe",
        r"\\?\C:\app.exe",
        r"C:\app.exe:stream",
        r"C:\sub\..\app.exe",
        r"C:\app.exe --arg",
        r"C:\CON.exe",
        r"C:\LPT1\app.exe",
        r"C:\app.exe.",
        "C:\\a\0.exe",
    ] {
        assert!(local::canonical(Path::new(path), false).is_none(), "{path}");
    }
    assert_ne!(
        identifier("source-a", "c:\\same.exe"),
        identifier("source-b", "c:\\same.exe")
    );
}

#[test]
fn equal_labels_keep_distinct_sources_and_targets_without_replacing_configuration() {
    let files = Files::new();
    let first = files.executable("first.exe");
    let second = files.executable("second.exe");
    let mut scan = Scan::new(HashSet::new());
    scan.add(
        "app-paths/hkcu/native/Same.exe",
        "Same".into(),
        first.clone(),
        None,
    );
    scan.add(
        "app-paths/hklm/native/Same.exe",
        "Same".into(),
        second.clone(),
        None,
    );
    let installed = scan.finish();
    let found = installed.search("Same").0;
    assert_eq!(found.len(), 2);
    assert_ne!(found[0].id, found[1].id);
    let paths: HashSet<_> = found
        .iter()
        .map(|i| match &installed.get(&i.id).unwrap().target {
            LauncherTarget::Executable { executable, .. } => executable.clone(),
            LauncherTarget::AppUserModelId(_) => panic!("expected executable target"),
        })
        .collect();
    assert_eq!(
        paths,
        HashSet::from([
            local::canonical(&first, false).unwrap(),
            local::canonical(&second, false).unwrap()
        ])
    );
    let reserved = found[0].id.clone();
    let mut scan = Scan::new(HashSet::from([reserved.clone()]));
    scan.add("app-paths/hkcu/native/Same.exe", "Same".into(), first, None);
    scan.add(
        "app-paths/hklm/native/Same.exe",
        "Same".into(),
        second,
        None,
    );
    let installed = scan.finish();
    assert!(installed.get(&reserved).is_none());
    assert_eq!(installed.search("Same").0.len(), 1);
}

#[test]
fn app_paths_deduplicates_against_start_menu_shortcuts_retains_aliases_and_skips_windows_apps() {
    std::thread::spawn(|| {
        let files = Files::new();
        let code_exe = files.executable("Code.exe");
        let player_exe = files.executable("wmplayer.exe");
        // SAFETY: fresh thread apartment, balanced after fixture COM creation.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        shortcut(
            &files.0.join("Visual Studio Code.lnk"),
            &code_exe,
            "",
            &files.0,
        );
        shortcut(
            &files.0.join("Windows Media Player.lnk"),
            &player_exe,
            "",
            &files.0,
        );
        // SAFETY: all creation COM objects have been dropped on this same thread.
        unsafe {
            CoUninitialize();
        }

        let registry = RegistryFixture::new();
        registry.value("code.exe", &code_exe.display().to_string(), REG_SZ);
        registry.value("MPLAYER2.EXE", &player_exe.display().to_string(), REG_SZ);

        let mut scan = Scan::new(HashSet::new());
        shortcuts::discover_test_directory(&mut scan, &files.0);
        registry::discover_test_key(&mut scan, registry.key);
        let installed = scan.finish();

        let code_matches = installed.search("code").0;
        assert_eq!(code_matches.len(), 1);
        assert_eq!(code_matches[0].label, "Visual Studio Code");

        let alias_matches = installed.search("mplayer2").0;
        assert_eq!(alias_matches.len(), 1);
        assert_eq!(alias_matches[0].label, "Windows Media Player");

        assert!(is_packaged_windows_apps_path(Path::new(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.2605.34.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe"
        )));
        assert!(!is_packaged_windows_apps_path(&code_exe));
    })
    .join()
    .unwrap();
}

#[test]
fn search_ranks_exact_and_prefix_matches_ahead_of_substring_and_ignores_aumid_publisher_hash_noise()
{
    let files = Files::new();
    let explorer_exe = files.executable("explorer.exe");
    let iexplore_exe = files.executable("iexplore.exe");
    let iediag_exe = files.executable("iediagcmd.exe");

    let mut scan = Scan::new(HashSet::new());
    scan.add(
        "start-menu/user/File Explorer.lnk",
        "File Explorer".into(),
        explorer_exe,
        None,
    );
    scan.add(
        "start-menu/common/Internet Explorer.lnk",
        "Internet Explorer".into(),
        iexplore_exe,
        None,
    );
    scan.add(
        "app-paths/hklm/native/iediagcmd.exe",
        "Diagnostics utility for Internet Explorer".into(),
        iediag_exe.clone(),
        None,
    );
    let diag_id = identifier(
        "app-paths/hklm/native/iediagcmd.exe",
        &local::canonical(&iediag_exe, false)
            .unwrap()
            .to_string_lossy()
            .to_lowercase(),
    );
    scan.app_path_only.insert(diag_id);
    scan.add_packaged(
        "apps-folder",
        "Game Bar".into(),
        "Microsoft.XboxGamingOverlay_8wekyb3d8bbwe!App".into(),
    );
    scan.add_packaged(
        "apps-folder",
        "Settings".into(),
        "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"
            .into(),
    );
    scan.add_packaged(
        "apps-folder",
        "Snipping Tool".into(),
        "Microsoft.ScreenSketch_8wekyb3d8bbwe!App".into(),
    );

    let installed = scan.finish();

    let explorer_labels: Vec<_> = installed
        .search("explorer")
        .0
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert_eq!(
        explorer_labels,
        vec![
            "File Explorer",
            "Internet Explorer",
            "Diagnostics utility for Internet Explorer",
        ]
    );

    // Publisher hash `_8wekyb3d8bbwe` and generic `Microsoft.` prefix must not pollute searches.
    assert!(installed.search("8wekyb3d8bbwe").0.is_empty());
    let s_labels: Vec<_> = installed
        .search("s")
        .0
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert_eq!(s_labels[0], "Settings");
    assert_eq!(s_labels[1], "Snipping Tool");
    assert!(!s_labels.contains(&"Game Bar".to_owned()));
}

#[test]
#[ignore = "read-only inventory of the current host; no launch or UI"]
fn actual_host_installed_directory_metadata() {
    let installed = Installed::discover(std::iter::empty()).unwrap();
    eprintln!(
        "installed_snapshot count={} incomplete={}",
        installed.entries.len(),
        installed.incomplete
    );
    assert!(installed.entries.len() <= MAX_ENTRIES);
    for query in [
        "PowerShell",
        "Edge",
        "Chrome",
        "Firefox",
        "Visual Studio",
        "Notepad",
        "Calculator",
        "Character Map",
        "System Information",
    ] {
        let (found, incomplete) = installed.search(query);
        eprintln!(
            "query={query:?} count={} incomplete={incomplete}",
            found.len()
        );
        for info in found {
            let launcher = installed.get(&info.id).unwrap();
            eprintln!(
                "  id={} label={:?} target={:?}",
                info.id, info.label, launcher.target
            );
        }
    }
}

#[test]
fn hot_refresh_detects_new_and_removed_shortcuts_and_coalesces_bursts() {
    use super::watch::{InstalledInventory, WatchSpec};
    use std::sync::{Condvar, Mutex};

    let files = Files::new();
    let dir = files.0.clone();
    let scan_dir = dir.clone();

    let scan_once = move |cancel: &Arc<AtomicBool>| -> Result<Option<Installed>> {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let path = scan_dir.clone();
        let installed = std::thread::spawn(move || {
            let mut scan = Scan::new(HashSet::new());
            shortcuts::discover_test_directory(&mut scan, &path);
            scan.finish()
        })
        .join()
        .unwrap();
        Ok(Some(installed))
    };

    let wakes = Arc::new((Mutex::new(0u64), Condvar::new()));
    let wake_signal = Arc::clone(&wakes);
    let initial = scan_once(&Arc::new(AtomicBool::new(false)))
        .unwrap()
        .unwrap();
    let mut inventory = InstalledInventory::new_for_test(
        initial,
        vec![WatchSpec::Directory {
            target: dir.clone(),
        }],
        Duration::from_millis(120),
        Duration::from_millis(600),
        Box::new(scan_once),
        Box::new(move || {
            let (lock, cv) = &*wake_signal;
            *lock.lock().unwrap() += 1;
            cv.notify_all();
        }),
    )
    .unwrap();

    let wait_for_wake = |expected: u64| {
        let (lock, cv) = &*wakes;
        let mut count = lock.lock().unwrap();
        let (guard, timeout) = cv
            .wait_timeout_while(count, Duration::from_secs(5), |c| *c < expected)
            .unwrap();
        count = guard;
        assert!(
            !timeout.timed_out() && *count >= expected,
            "timed out waiting for hot-refresh wake #{expected}, got {}",
            *count
        );
    };

    assert!(inventory.search("tightvnc").0.is_empty());

    // 1. Install a burst of shortcuts quickly; verify they coalesce into a single scan
    //    and make newly installed apps searchable without restarting the host.
    let target = files.executable("tvnviewer.exe");
    let burst_targets: Vec<PathBuf> = (0..5)
        .map(|i| files.executable(&format!("burst_tool_{i}.exe")))
        .collect();
    let dir_for_com = dir.clone();
    let target_for_com = target.clone();
    std::thread::spawn(move || {
        // SAFETY: dedicated test thread STA balanced below.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        shortcut(
            &dir_for_com.join("TightVNC Viewer.lnk"),
            &target_for_com,
            "",
            &dir_for_com,
        );
        for (i, burst_exe) in burst_targets.iter().enumerate() {
            shortcut(
                &dir_for_com.join(format!("Burst Tool {i}.lnk")),
                burst_exe,
                "",
                &dir_for_com,
            );
        }
        // SAFETY: all COM interfaces dropped before CoUninitialize.
        unsafe {
            CoUninitialize();
        }
    })
    .join()
    .unwrap();

    wait_for_wake(1);
    assert!(inventory.sync());
    assert_eq!(
        inventory.refresh_count(),
        1,
        "bursty installer writes must coalesce into one discovery pass"
    );
    let matches = inventory.search("tightvnc").0;
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].label, "TightVNC Viewer");
    assert_eq!(inventory.search("burst tool").0.len(), 5);
    assert_eq!(
        inventory.get(&matches[0].id).unwrap().target,
        LauncherTarget::Executable {
            executable: local::canonical(&target, false).unwrap(),
            arguments: Vec::new(),
            directory: local::canonical(&dir, true),
        }
    );

    // 2. Removing the shortcut hot-refreshes it out of the search index.
    let before_remove = inventory.refresh_count();
    std::fs::remove_file(dir.join("TightVNC Viewer.lnk")).unwrap();
    wait_for_wake(before_remove + 1);
    assert!(inventory.sync());
    assert!(inventory.search("tightvnc").0.is_empty());

    // 3. Triggering a write and dropping immediately must cancel and close handles
    //    promptly (< 250 ms) so `Files::drop` can delete the directory cleanly.
    std::fs::write(dir.join("trigger.tmp"), b"x").unwrap();
    let drop_start = Instant::now();
    drop(inventory);
    assert!(
        drop_start.elapsed() < Duration::from_millis(250),
        "InstalledInventory::drop stalled for {:?}",
        drop_start.elapsed()
    );
}

#[test]
fn hot_refresh_upgrades_absent_app_paths_parent_watch_to_subtree_watch() {
    use super::watch::{InstalledInventory, WatchSpec};
    use std::sync::{Condvar, Mutex};

    let files = Files::new();
    let exe1 = files.executable("newtool.exe");
    let exe2 = files.executable("secondtool.exe");

    let parent_subkey = format!("Software\\AnyRemoteTests\\HotRefresh-{:032x}", fixture_id());
    let app_paths_subkey = format!("{parent_subkey}\\App Paths");
    let parent_wide = wide(parent_subkey.as_ref());
    let mut parent_key = HKEY::default();
    // SAFETY: creates a unique isolated test parent key without creating `App Paths` yet.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(parent_wide.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut parent_key,
            None,
        )
        .ok()
        .unwrap();
    }
    struct KeyGuard {
        key: HKEY,
        path: Vec<u16>,
    }
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            // SAFETY: removes only our unique isolated test subtree.
            unsafe {
                let _ = RegCloseKey(self.key);
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(self.path.as_ptr()));
            }
        }
    }
    let _guard = KeyGuard {
        key: parent_key,
        path: parent_wide,
    };

    let scan_subkey = app_paths_subkey.clone();
    let scan_once = move |cancel: &Arc<AtomicBool>| -> Result<Option<Installed>> {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut scan = Scan::new(HashSet::new());
        let w = wide(scan_subkey.as_ref());
        let mut key = HKEY::default();
        // SAFETY: read-only open of our isolated test subkey if it exists.
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(w.as_ptr()),
                None,
                KEY_READ,
                &mut key,
            )
        } == windows::Win32::Foundation::ERROR_SUCCESS
        {
            registry::discover_test_key(&mut scan, key);
            // SAFETY: closes handle opened immediately above.
            unsafe {
                let _ = RegCloseKey(key);
            }
        }
        Ok(Some(scan.finish()))
    };

    let wakes = Arc::new((Mutex::new(0u64), Condvar::new()));
    let wake_signal = Arc::clone(&wakes);
    let initial = scan_once(&Arc::new(AtomicBool::new(false)))
        .unwrap()
        .unwrap();
    let mut inventory = InstalledInventory::new_for_test(
        initial,
        vec![WatchSpec::Registry {
            root: HKEY_CURRENT_USER.0 as isize,
            subkey: app_paths_subkey.clone(),
            parent_subkey: Some(parent_subkey),
            view: 0,
            subtree: true,
            filter: (REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET).0,
        }],
        Duration::from_millis(80),
        Duration::from_millis(400),
        Box::new(scan_once),
        Box::new(move || {
            let (lock, cv) = &*wake_signal;
            *lock.lock().unwrap() += 1;
            cv.notify_all();
        }),
    )
    .unwrap();

    let wait_for_wake = |expected: u64| {
        let (lock, cv) = &*wakes;
        let mut count = lock.lock().unwrap();
        let (guard, timeout) = cv
            .wait_timeout_while(count, Duration::from_secs(5), |c| *c < expected)
            .unwrap();
        count = guard;
        assert!(
            !timeout.timed_out() && *count >= expected,
            "timed out waiting for registry wake #{expected}, got {}",
            *count
        );
    };

    let write_app_path = |name: &str, target: &Path| {
        let full = wide(format!("{app_paths_subkey}\\{name}").as_ref());
        let data: Vec<u8> = target
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut key = HKEY::default();
        // SAFETY: creates a value strictly inside our unique isolated test subtree.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(full.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut key,
                None,
            )
            .ok()
            .unwrap();
            RegSetValueExW(key, PCWSTR::null(), None, REG_SZ, Some(&data))
                .ok()
                .unwrap();
            RegCloseKey(key).ok().unwrap();
        }
    };

    // 1. Creating `App Paths` + first tool triggers the parent watch, auto-upgrades
    //    to the `App Paths` subtree watch, and discovers `newtool`.
    write_app_path("NewTool.exe", &exe1);
    wait_for_wake(1);
    assert!(inventory.sync());
    assert_eq!(inventory.search("newtool").0.len(), 1);

    // 2. Adding a second subkey proves the upgraded `App Paths` subtree watch is live
    //    (the non-subtree parent watch alone would NOT fire on grandchild creation!).
    let before_second = inventory.refresh_count();
    write_app_path("SecondTool.exe", &exe2);
    wait_for_wake(before_second + 1);
    assert!(inventory.sync());
    assert_eq!(inventory.search("secondtool").0.len(), 1);

    drop(inventory);
}

#[path = "environment_tests.rs"]
mod environment_links;
