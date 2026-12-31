//! Explicit machine registration and separate current-user enablement.

use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_text::service_support::{CLSID, PROFILE};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::Write,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::*,
        Globalization::GetUserDefaultUILanguage,
        System::{Com::*, Registry::*},
        UI::{Input::KeyboardAndMouse::HKL, TextServices::*},
    },
    core::{GUID, Interface, PCWSTR, w},
};

const MAX_RECORD_BYTES: u64 = 64 * 1024;
const MAX_LANGUAGES: usize = 1024;

mod preferences;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn class_key() -> String {
    format!("Software\\Classes\\CLSID\\{{{CLSID:?}}}")
}

fn tip_key() -> String {
    format!("Software\\Microsoft\\CTF\\TIP\\{{{CLSID:?}}}")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    clsid: String,
    profile: String,
    installation: String,
    dll: PathBuf,
    languages: Vec<u16>,
}

fn is_valid_installation_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1
                && self.clsid == format!("{CLSID:?}")
                && self.profile == format!("{PROFILE:?}"),
            "record belongs to another component/profile"
        );
        ensure!(
            is_valid_installation_id(&self.installation),
            "invalid installation identity"
        );
        ensure!(
            self.dll.is_absolute() && self.dll.to_str().is_some_and(|p| !p.contains('\0')),
            "record DLL must be an absolute Unicode path"
        );
        ensure!(
            !self.languages.is_empty()
                && self.languages.len() <= MAX_LANGUAGES
                && self.languages.iter().all(|id| *id != 0)
                && self
                    .languages
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .len()
                    == self.languages.len(),
            "invalid recorded language set"
        );
        Ok(())
    }

    fn read(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path).context("read installation ownership record")?;
        ensure!(
            file.metadata()?.len() <= MAX_RECORD_BYTES,
            "installation record is too large"
        );
        // Take also bounds a concurrently extended file.
        let value: Self = serde_json::from_reader(std::io::Read::take(file, MAX_RECORD_BYTES + 1))?;
        value.validate()?;
        Ok(value)
    }
}

struct Apartment;

impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: the installer owns its fresh main STA thread.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful initialization on this thread.
        unsafe {
            CoUninitialize();
        }
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle is uniquely owned.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_with_access(hive: HKEY, path: &str, access: REG_SAM_FLAGS) -> Result<Option<Key>> {
    let mut result = HKEY::default();
    // SAFETY: the path is terminated and the output points to live storage.
    let status =
        unsafe { RegOpenKeyExW(hive, PCWSTR(wide(path).as_ptr()), None, access, &mut result) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    status.ok()?;
    Ok(Some(Key(result)))
}

fn open(hive: HKEY, path: &str) -> Result<Option<Key>> {
    open_with_access(hive, path, KEY_READ)
}

fn create_or_open_key(hive: HKEY, path: &str, access: REG_SAM_FLAGS) -> Result<Key> {
    let mut raw = HKEY::default();
    // SAFETY: path is NUL-terminated and output handle points to live storage.
    unsafe {
        RegCreateKeyExW(
            hive,
            PCWSTR(wide(path).as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            access,
            None,
            &mut raw,
            None,
        )
        .ok()?;
    }
    Ok(Key(raw))
}

fn write_string_if_changed(key: &Key, name: PCWSTR, value: &str) -> Result<()> {
    if read_string(key, name).ok().flatten().as_deref() == Some(value) {
        return Ok(());
    }
    write_string(key, name, value)
}

fn read_string(key: &Key, name: PCWSTR) -> Result<Option<String>> {
    let (mut size, mut kind) = (0, REG_VALUE_TYPE::default());
    // SAFETY: this query only obtains the value type and allocation length.
    let status =
        unsafe { RegQueryValueExW(key.0, name, None, Some(&mut kind), None, Some(&mut size)) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status.ok()?;
    ensure!(
        kind == REG_SZ && (2..=65536).contains(&size) && size.is_multiple_of(2),
        "invalid registry string"
    );
    let capacity = size;
    let mut units = vec![0u16; size as usize / 2];
    // SAFETY: the byte capacity is supplied and the allocation has u16 alignment.
    unsafe {
        RegQueryValueExW(
            key.0,
            name,
            None,
            Some(&mut kind),
            Some(units.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()?;
    }
    ensure!(
        kind == REG_SZ && size <= capacity && size >= 2 && size.is_multiple_of(2),
        "registry value changed type/size"
    );
    units.truncate(size as usize / 2);
    ensure!(
        units.pop() == Some(0) && !units.contains(&0),
        "registry string is not exactly terminated"
    );
    Ok(Some(String::from_utf16(&units)?))
}

fn write_string(key: &Key, name: PCWSTR, value: &str) -> Result<()> {
    let units = wide(value);
    // SAFETY: the byte slice covers the live terminated UTF-16 allocation.
    unsafe {
        RegSetValueExW(
            key.0,
            name,
            None,
            REG_SZ,
            Some(std::slice::from_raw_parts(
                units.as_ptr().cast(),
                units.len() * 2,
            )),
        )
        .ok()?;
    }
    Ok(())
}

fn create_new_key(hive: HKEY, path: &str) -> Result<Key> {
    let (mut raw, mut disposition) = (HKEY::default(), REG_CREATE_KEY_DISPOSITION::default());
    // SAFETY: outputs are live; disposition distinguishes creation atomically from opening.
    unsafe {
        RegCreateKeyExW(
            hive,
            PCWSTR(wide(path).as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut raw,
            Some(&mut disposition),
        )
        .ok()?;
    }
    let key = Key(raw);
    ensure!(
        disposition == REG_CREATED_NEW_KEY,
        "registration already exists; refusing overwrite"
    );
    Ok(key)
}

fn profiles() -> Result<ITfInputProcessorProfiles> {
    // SAFETY: callers hold the STA apartment throughout all interface lifetimes.
    Ok(unsafe { CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)? })
}

fn languages(api: &ITfInputProcessorProfiles) -> Result<BTreeSet<u16>> {
    let (mut pointer, mut count) = (std::ptr::null_mut(), 0);
    // SAFETY: TSF allocates the returned array; all exits free it below.
    let result = unsafe { api.GetLanguageList(&mut pointer, &mut count) };
    let values = if result.is_ok() && !pointer.is_null() && count as usize <= MAX_LANGUAGES {
        // SAFETY: a successful call supplied count initialized elements.
        unsafe { std::slice::from_raw_parts(pointer, count as usize).to_vec() }
    } else {
        Vec::new()
    };
    // SAFETY: this is the task-allocated array, or null.
    unsafe {
        CoTaskMemFree(Some(pointer.cast()));
    }
    result?;
    ensure!(
        count as usize <= MAX_LANGUAGES && (count == 0 || !pointer.is_null()),
        "invalid TSF language list"
    );
    Ok(values.into_iter().collect())
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        PathBuf::from(rest)
    } else {
        path
    }
}

fn categories() -> [GUID; 6] {
    [
        GUID_TFCAT_TIP_KEYBOARD,
        GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
        GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
        GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
        GUID_TFCAT_TIPCAP_COMLESS,
        GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    ]
}

fn verify_owner(record: &Record) -> Result<()> {
    let root =
        open(HKEY_LOCAL_MACHINE, &class_key())?.context("owned COM registration is absent")?;
    ensure!(
        read_string(&root, w!("AnyRemoteInstallation"))?.as_deref() == Some(&record.installation)
            && read_string(&root, w!("AnyRemoteProfile"))?.as_deref() == Some(&record.profile),
        "registration no longer belongs to this installation/profile"
    );
    let server = open(HKEY_LOCAL_MACHINE, &(class_key() + "\\InprocServer32"))?;
    if let Some(server) = server {
        ensure!(
            read_string(&server, PCWSTR::null())?
                .map(PathBuf::from)
                .as_ref()
                == Some(&record.dll),
            "registered DLL differs from the owned installation"
        );
    }
    ensure!(
        open(HKEY_CURRENT_USER, &class_key())?.is_none(),
        "current-user COM override exists"
    );
    Ok(())
}

fn owned_profiles(api: &ITfInputProcessorProfiles, record: &Record) -> Result<Vec<u16>> {
    // GetLanguageList can omit languages without a current-user input profile.
    // Query our installed machine profiles for those languages too. A profile
    // already removed during rollback can no longer be enumerated (E_FAIL).
    let mut all = languages(api)?;
    for &language in &record.languages {
        let key = format!(
            "{}\\LanguageProfile\\0x{language:08x}\\{{{PROFILE:?}}}",
            tip_key()
        );
        if !all.contains(&language) && open(HKEY_LOCAL_MACHINE, &key)?.is_some() {
            all.insert(language);
        }
    }
    let mut found = Vec::new();
    for language in all {
        // SAFETY: the enumerator and its outputs remain in this STA.
        let enumerator = unsafe { api.EnumLanguageProfiles(language)? };
        let mut ended = false;
        for _ in 0..4096 {
            let (mut items, mut count) = ([TF_LANGUAGEPROFILE::default()], 0);
            // SAFETY: one initialized output slot with a fetched-count pointer.
            unsafe {
                enumerator.Next(&mut items, &mut count)?;
            }
            if count == 0 {
                ended = true;
                break;
            }
            ensure!(count == 1, "invalid profile enumeration count");
            let item = &items[0];
            if item.clsid == CLSID {
                ensure!(
                    item.guidProfile == PROFILE && record.languages.contains(&language),
                    "class has an unrecorded profile; refusing removal"
                );
                found.push(language);
            }
        }
        ensure!(ended, "TSF profile enumeration exceeds limit");
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

fn cleanup(
    record: &Record,
    registered_languages: &[u16],
    registered_categories: &[GUID],
    unregister: bool,
) -> Result<()> {
    // Every owned cleanup stage is attempted. Keep the COM ownership marker if any
    // step fails, so a later invocation can verify and finish this same installation.
    let mut failures = Vec::new();
    // SAFETY: this function runs within the installer's apartment.
    let manager: windows::core::Result<ITfCategoryMgr> =
        unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER) };
    match manager {
        Ok(manager) => {
            for category in registered_categories {
                let item_key = format!(
                    "{}\\Category\\Item\\{{{CLSID:?}}}\\{{{category:?}}}",
                    tip_key()
                );
                if open(HKEY_LOCAL_MACHINE, &item_key)?.is_none() {
                    continue;
                }
                // SAFETY: only the owned class's actually-registered category membership is removed.
                if let Err(error) = unsafe { manager.UnregisterCategory(&CLSID, category, &CLSID) }
                {
                    failures.push(format!("remove category {category:?}: {error}"));
                }
            }
        }
        Err(error) => failures.push(format!("category manager: {error}")),
    }
    match profiles() {
        Ok(api) => {
            let mgr = api.cast::<ITfInputProcessorProfileMgr>().ok();
            for language in registered_languages {
                let result = if let Some(mgr) = &mgr {
                    // SAFETY: the exact class, recorded language and profile are supplied in this STA.
                    unsafe { mgr.UnregisterProfile(&CLSID, *language, &PROFILE, 0) }.or_else(|_| {
                        // SAFETY: fallback removal for the same owned class/language/profile.
                        unsafe { api.RemoveLanguageProfile(&CLSID, *language, &PROFILE) }
                    })
                } else {
                    // SAFETY: the exact class, recorded language and profile are supplied in this STA.
                    unsafe { api.RemoveLanguageProfile(&CLSID, *language, &PROFILE) }
                };
                if let Err(error) = result {
                    failures.push(format!("remove profile {language:#06x}: {error}"));
                }
            }
            if unregister {
                // SAFETY: this newly claimed class cannot contain another installation.
                if let Err(error) = unsafe { api.Unregister(&CLSID) } {
                    failures.push(format!("unregister text service: {error}"));
                }
            }
        }
        Err(error) => failures.push(format!("profile manager: {error:#}")),
    }
    ensure!(
        failures.is_empty(),
        "cleanup incomplete; ownership retained: {}",
        failures.join("; ")
    );
    // SAFETY: this exact class was either newly created here or verified against record.
    let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(wide(&class_key()).as_ptr())) };
    if status != ERROR_FILE_NOT_FOUND {
        status.ok()?;
    }
    ensure!(
        open(HKEY_LOCAL_MACHINE, &class_key())?.is_none(),
        "COM registration remains for {}",
        record.installation
    );
    Ok(())
}

fn install(dll: PathBuf, record_path: PathBuf) -> Result<()> {
    let (_, canonical_dll) = install_machine_component(dll, record_path.clone())?;
    println!(
        "{}",
        serde_json::json!({"event":"text_service_installed","scope":"machine_component",
        "dll":canonical_dll,"profile":format!("{PROFILE:?}"),"record":record_path})
    );
    Ok(())
}

fn resolve_existing_dll(dll: PathBuf, label: &str) -> Result<PathBuf> {
    ensure!(dll.is_absolute(), "{label} must be an absolute path");
    let dll = strip_verbatim_prefix(
        dll.canonicalize()
            .with_context(|| format!("resolve {label}"))?,
    );
    ensure!(dll.is_file(), "{label} is not a file");
    Ok(dll)
}

fn write_record_atomic(path: &Path, record: &Record) -> Result<()> {
    record.validate()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".record-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let bytes = serde_json::to_vec_pretty(record)?;
    let written = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .context("create temporary installation ownership record")?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).context("replace installation ownership record");
    }
    Ok(())
}

fn install_machine_component(dll: PathBuf, record_path: PathBuf) -> Result<(String, PathBuf)> {
    let dll = resolve_existing_dll(dll, "--dll")?;
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        ensure!(
            open(hive, &class_key())?.is_none(),
            "text COM class or current-user override already exists; refusing overwrite"
        );
    }
    ensure!(
        open(HKEY_LOCAL_MACHINE, &tip_key())?.is_none(),
        "machine text service is already registered; refusing overwrite"
    );
    if let Some(key) = open(HKEY_CURRENT_USER, &tip_key())? {
        // EnableLanguageProfile is a current-user preference. Windows can keep
        // Enable=0 after RemoveLanguageProfile/Unregister remove the component.
        // Recognize only that inert shape; never claim or delete user preferences.
        preferences::check_disabled(&key).context(
            "current-user TIP contains registration or unknown preferences; refusing overwrite",
        )?;
    }
    let _apartment = Apartment::new()?;
    let api = profiles()?;
    // Register ONLY for the machine/user's actually installed TSF languages.
    // Never inject unrelated languages (e.g. zh-TW/ja-JP/ko-KR) into the user's
    // taskbar input switcher.
    let mut languages = languages(&api)?;
    if languages.is_empty() {
        // SAFETY: read-only user UI language lookup.
        let fallback = unsafe { GetUserDefaultUILanguage() };
        languages.insert(if fallback != 0 { fallback } else { 0x0409 });
    }
    // SAFETY: CoCreateGuid writes no shared application state.
    let installation = unsafe { CoCreateGuid()? };
    let record = Record {
        version: 1,
        clsid: format!("{CLSID:?}"),
        profile: format!("{PROFILE:?}"),
        installation: format!("{installation:?}"),
        dll,
        languages: languages.into_iter().collect(),
    };
    record.validate()?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&record_path)
        .context("create installation ownership record")?;
    file.write_all(&serde_json::to_vec_pretty(&record)?)?;
    file.sync_all()?;
    let root = create_new_key(HKEY_LOCAL_MACHINE, &class_key())?;
    let mut added = Vec::new();
    let mut added_categories = Vec::new();
    let mut registered = false;
    let result = (|| -> Result<()> {
        write_string(&root, w!("AnyRemoteInstallation"), &record.installation)?;
        write_string(&root, w!("AnyRemoteProfile"), &record.profile)?;
        let server = create_new_key(root.0, "InprocServer32")?;
        let dll = record.dll.to_str().context("DLL path is not Unicode")?;
        write_string(&server, PCWSTR::null(), dll)?;
        write_string(&server, w!("ThreadingModel"), "Apartment")?;
        // Include attempted mutations in rollback even if a native call partially fails.
        registered = true;
        // SAFETY: the class was atomically claimed and is new to this installation.
        unsafe {
            api.Register(&CLSID)?;
        }
        let mgr: ITfInputProcessorProfileMgr = api.cast()?;
        let desc = wide("AnyRemote remote text");
        let icon = wide(dll);
        for language in &record.languages {
            // SAFETY: NUL-terminated UTF-16 slices belong to this call; hidden from
            // Windows Settings UI and disabled by default so the local Win+Space
            // switcher stays uncluttered while idle. The Host transiently enables
            // only the target thread's active language during an active remote text
            // lease and restores it to disabled immediately on release.
            unsafe {
                mgr.RegisterProfile(
                    &CLSID,
                    *language,
                    &PROFILE,
                    &desc,
                    &icon,
                    0,
                    HKL::default(),
                    0,
                    false,
                    TF_RP_HIDDENINSETTINGUI,
                )?;
            }
            added.push(*language);
        }
        // SAFETY: returned interface remains on this STA.
        let manager: ITfCategoryMgr =
            unsafe { CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)? };
        for category in categories() {
            added_categories.push(category);
            // SAFETY: fixed memberships of only the newly registered class.
            unsafe {
                manager.RegisterCategory(&CLSID, &category, &CLSID)?;
            }
        }
        Ok(())
    })();
    drop(root);
    if let Err(error) = result {
        let rollback = cleanup(&record, &added, &added_categories, registered);
        bail!(
            "installation failed: {error:#}; rollback: {rollback:?}; ownership record retained at {}",
            record_path.display()
        );
    }
    Ok((record.installation, record.dll))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnsureProbe {
    clsid_exists: bool,
    clsid_owned: bool,
    inproc_exists: bool,
    tip_exists: bool,
    tip_categories_complete: bool,
    tip_language_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnsureAction {
    FreshInstall,
    RetargetInPlace,
    RepairAndInstall,
    ForeignConflict,
}

fn classify_ensure_state(state: EnsureProbe) -> EnsureAction {
    if state.clsid_exists && !state.clsid_owned {
        return EnsureAction::ForeignConflict;
    }
    if !state.clsid_exists && !state.tip_exists {
        return EnsureAction::FreshInstall;
    }
    if state.clsid_exists
        && state.clsid_owned
        && state.inproc_exists
        && state.tip_exists
        && state.tip_categories_complete
        && state.tip_language_count > 0
    {
        return EnsureAction::RetargetInPlace;
    }
    if state.clsid_owned || state.tip_language_count > 0 {
        return EnsureAction::RepairAndInstall;
    }
    EnsureAction::ForeignConflict
}

fn installed_tip_languages() -> Result<Vec<u16>> {
    let lang_root_path = format!("{}\\LanguageProfile", tip_key());
    let Some(lang_root) = open(HKEY_LOCAL_MACHINE, &lang_root_path)? else {
        return Ok(Vec::new());
    };
    let profile_subkey = format!("{{{PROFILE:?}}}");
    let mut found = Vec::new();
    for index in 0..=MAX_LANGUAGES as u32 {
        let mut name = [0u16; 64];
        let mut name_len = name.len() as u32;
        // SAFETY: output buffer and length remain live for the enumeration call.
        let status = unsafe {
            RegEnumKeyExW(
                lang_root.0,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        status.ok()?;
        let subkey_name = String::from_utf16(&name[..name_len as usize])?;
        let Some(hex) = subkey_name
            .strip_prefix("0x")
            .or_else(|| subkey_name.strip_prefix("0X"))
        else {
            continue;
        };
        let Ok(lang_id) = u32::from_str_radix(hex, 16) else {
            continue;
        };
        if lang_id == 0 || lang_id > u32::from(u16::MAX) {
            continue;
        }
        let profile_path = format!("{subkey_name}\\{profile_subkey}");
        if open(lang_root.0, &profile_path)?.is_some() {
            found.push(lang_id as u16);
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

fn tip_categories_complete() -> Result<bool> {
    for category in categories() {
        let item_key = format!(
            "{}\\Category\\Item\\{{{CLSID:?}}}\\{{{category:?}}}",
            tip_key()
        );
        if open(HKEY_LOCAL_MACHINE, &item_key)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_wow64_clsid(installation: &str, dll32: &Path) -> Result<()> {
    let expected_profile = format!("{PROFILE:?}");
    let dll32_str = dll32.to_str().context("32-bit DLL path is not Unicode")?;
    let access = KEY_READ | KEY_WRITE | KEY_WOW64_32KEY;
    if let Some(existing) =
        open_with_access(HKEY_LOCAL_MACHINE, &class_key(), KEY_READ | KEY_WOW64_32KEY)?
        && let Some(profile) = read_string(&existing, w!("AnyRemoteProfile"))?
    {
        ensure!(
            profile == expected_profile,
            "32-bit WoW64 COM class belongs to another profile; refusing overwrite"
        );
    }
    let root = create_or_open_key(HKEY_LOCAL_MACHINE, &class_key(), access)?;
    write_string_if_changed(&root, w!("AnyRemoteInstallation"), installation)?;
    write_string_if_changed(&root, w!("AnyRemoteProfile"), &expected_profile)?;
    let server = create_or_open_key(root.0, "InprocServer32", access)?;
    write_string_if_changed(&server, PCWSTR::null(), dll32_str)?;
    write_string_if_changed(&server, w!("ThreadingModel"), "Apartment")?;
    Ok(())
}

fn delete_wow64_clsid() {
    let expected_profile = format!("{PROFILE:?}");
    let read_access = KEY_READ | KEY_WOW64_32KEY;
    if let Ok(Some(existing)) = open_with_access(HKEY_LOCAL_MACHINE, &class_key(), read_access)
        && let Ok(Some(profile)) = read_string(&existing, w!("AnyRemoteProfile"))
        && profile != expected_profile
    {
        return;
    }
    let clsid_subkey = wide(&class_key());
    // SAFETY: deletes only our own CLSID subkey in the 32-bit WoW64 registry view.
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(clsid_subkey.as_ptr()),
            Some(0),
            KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_32KEY,
            &mut key,
        )
        .is_ok()
        {
            let _ = RegDeleteTreeW(key, PCWSTR::null());
            let _ = RegCloseKey(key);
        }
        let _ = RegDeleteKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(clsid_subkey.as_ptr()),
            KEY_WOW64_32KEY.0,
            Some(0),
        );
    }
}

fn repair_cleanup_owned(installed_languages: &[u16]) -> Result<()> {
    {
        let _apartment = Apartment::new()?;
        // SAFETY: STA COM cleanup of our verified-owned categories/profiles/TIP.
        if let Ok(manager) = unsafe {
            CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)
        } {
            for category in categories() {
                let item_key = format!(
                    "{}\\Category\\Item\\{{{CLSID:?}}}\\{{{category:?}}}",
                    tip_key()
                );
                if open(HKEY_LOCAL_MACHINE, &item_key)?.is_some() {
                    // SAFETY: owned category entry verified present.
                    let _ = unsafe { manager.UnregisterCategory(&CLSID, &category, &CLSID) };
                }
            }
        }
        if let Ok(api) = profiles() {
            let mgr = api.cast::<ITfInputProcessorProfileMgr>().ok();
            for &language in installed_languages {
                if let Some(mgr) = &mgr {
                    // SAFETY: owned language profile cleanup in this STA.
                    let _ = unsafe { mgr.UnregisterProfile(&CLSID, language, &PROFILE, 0) }
                        .or_else(|_| unsafe {
                            api.RemoveLanguageProfile(&CLSID, language, &PROFILE)
                        });
                } else {
                    // SAFETY: owned language profile cleanup in this STA.
                    let _ = unsafe { api.RemoveLanguageProfile(&CLSID, language, &PROFILE) };
                }
            }
            if open(HKEY_LOCAL_MACHINE, &tip_key())?.is_some() {
                // SAFETY: owned TIP unregistration in this STA.
                let _ = unsafe { api.Unregister(&CLSID) };
            }
        }
    }
    delete_wow64_clsid();
    for path in [class_key(), tip_key()] {
        // SAFETY: owned HKLM registration keys verified before entering RepairAndInstall.
        let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(wide(&path).as_ptr())) };
        if status != ERROR_FILE_NOT_FOUND && status != ERROR_PATH_NOT_FOUND {
            status.ok()?;
        }
    }
    Ok(())
}

fn ensure_installed(dll: PathBuf, dll32: Option<PathBuf>, record_path: PathBuf) -> Result<()> {
    let dll = resolve_existing_dll(dll, "--dll")?;
    let dll32 = match dll32 {
        Some(path) => Some(resolve_existing_dll(path, "--dll32")?),
        None => None,
    };
    ensure!(
        open(HKEY_CURRENT_USER, &class_key())?.is_none(),
        "current-user COM override exists; refusing modification"
    );

    let expected_profile = format!("{PROFILE:?}");
    let clsid_key = open(HKEY_LOCAL_MACHINE, &class_key())?;
    let clsid_exists = clsid_key.is_some();
    let clsid_owned = match &clsid_key {
        Some(key) => {
            read_string(key, w!("AnyRemoteProfile"))?.as_deref() == Some(expected_profile.as_str())
        }
        None => false,
    };
    let inproc_exists = open(HKEY_LOCAL_MACHINE, &(class_key() + "\\InprocServer32"))?.is_some();
    let tip_exists = open(HKEY_LOCAL_MACHINE, &tip_key())?.is_some();
    let tip_languages = installed_tip_languages()?;
    let tip_cats_ok = if tip_exists {
        tip_categories_complete()?
    } else {
        false
    };
    drop(clsid_key);

    let action = classify_ensure_state(EnsureProbe {
        clsid_exists,
        clsid_owned,
        inproc_exists,
        tip_exists,
        tip_categories_complete: tip_cats_ok,
        tip_language_count: tip_languages.len(),
    });

    match action {
        EnsureAction::ForeignConflict => {
            bail!(
                "existing text COM/TIP registration does not belong to AnyRemote; refusing overwrite"
            );
        }
        EnsureAction::RetargetInPlace => {
            let root = open_with_access(HKEY_LOCAL_MACHINE, &class_key(), KEY_READ | KEY_WRITE)?
                .context("owned COM registration vanished during retarget")?;
            let installation = match read_string(&root, w!("AnyRemoteInstallation"))? {
                Some(existing) if is_valid_installation_id(&existing) => existing,
                _ => {
                    // SAFETY: CoCreateGuid writes no shared application state.
                    let created = format!("{:?}", unsafe { CoCreateGuid()? });
                    write_string(&root, w!("AnyRemoteInstallation"), &created)?;
                    created
                }
            };
            let server = create_or_open_key(root.0, "InprocServer32", KEY_READ | KEY_WRITE)?;
            let dll_str = dll.to_str().context("DLL path is not Unicode")?;
            write_string_if_changed(&server, PCWSTR::null(), dll_str)?;
            write_string_if_changed(&server, w!("ThreadingModel"), "Apartment")?;
            for &lang in &tip_languages {
                let profile_path = format!(
                    "{}\\LanguageProfile\\0x{lang:08x}\\{{{PROFILE:?}}}",
                    tip_key()
                );
                if let Some(profile_key) =
                    open_with_access(HKEY_LOCAL_MACHINE, &profile_path, KEY_READ | KEY_WRITE)?
                {
                    write_string_if_changed(&profile_key, w!("IconFile"), dll_str)?;
                }
            }
            if let Some(dll32) = &dll32 {
                write_wow64_clsid(&installation, dll32)?;
            } else {
                // Avoid retaining a dangling 32-bit WoW64 registration pointing
                // at a missing DLL when no x86 companion was supplied.
                if let Some(server32) = open_with_access(
                    HKEY_LOCAL_MACHINE,
                    &(class_key() + "\\InprocServer32"),
                    KEY_READ | KEY_WOW64_32KEY,
                )? && let Some(path32) = read_string(&server32, PCWSTR::null())?
                    && !Path::new(&path32).is_file()
                {
                    delete_wow64_clsid();
                }
            }
            let record = Record {
                version: 1,
                clsid: format!("{CLSID:?}"),
                profile: expected_profile,
                installation,
                dll: dll.clone(),
                languages: tip_languages,
            };
            write_record_atomic(&record_path, &record)?;
            println!(
                "{}",
                serde_json::json!({
                    "event": "text_service_ensured",
                    "action": "retarget_in_place",
                    "scope": "machine_component",
                    "dll": dll,
                    "dll32": dll32,
                    "record": record_path,
                })
            );
            Ok(())
        }
        EnsureAction::RepairAndInstall => {
            repair_cleanup_owned(&tip_languages)?;
            let _ = std::fs::remove_file(&record_path);
            let (installation, canonical_dll) =
                install_machine_component(dll, record_path.clone())?;
            if let Some(dll32) = &dll32 {
                write_wow64_clsid(&installation, dll32)?;
            } else {
                // Avoid retaining a dangling 32-bit WoW64 registration pointing
                // at a missing DLL when no x86 companion was supplied.
                if let Some(server32) = open_with_access(
                    HKEY_LOCAL_MACHINE,
                    &(class_key() + "\\InprocServer32"),
                    KEY_READ | KEY_WOW64_32KEY,
                )? && let Some(path32) = read_string(&server32, PCWSTR::null())?
                    && !Path::new(&path32).is_file()
                {
                    delete_wow64_clsid();
                }
            }
            println!(
                "{}",
                serde_json::json!({
                    "event": "text_service_ensured",
                    "action": "repair_and_install",
                    "scope": "machine_component",
                    "dll": canonical_dll,
                    "dll32": dll32,
                    "record": record_path,
                })
            );
            Ok(())
        }
        EnsureAction::FreshInstall => {
            let _ = std::fs::remove_file(&record_path);
            let (installation, canonical_dll) =
                install_machine_component(dll, record_path.clone())?;
            if let Some(dll32) = &dll32 {
                write_wow64_clsid(&installation, dll32)?;
            } else {
                // Avoid retaining a dangling 32-bit WoW64 registration pointing
                // at a missing DLL when no x86 companion was supplied.
                if let Some(server32) = open_with_access(
                    HKEY_LOCAL_MACHINE,
                    &(class_key() + "\\InprocServer32"),
                    KEY_READ | KEY_WOW64_32KEY,
                )? && let Some(path32) = read_string(&server32, PCWSTR::null())?
                    && !Path::new(&path32).is_file()
                {
                    delete_wow64_clsid();
                }
            }
            println!(
                "{}",
                serde_json::json!({
                    "event": "text_service_ensured",
                    "action": "fresh_install",
                    "scope": "machine_component",
                    "dll": canonical_dll,
                    "dll32": dll32,
                    "record": record_path,
                })
            );
            Ok(())
        }
    }
}

fn set_enabled(record_path: PathBuf, enabled: bool) -> Result<()> {
    let record = Record::read(&record_path)?;
    verify_owner(&record)?;
    ensure!(
        open(HKEY_LOCAL_MACHINE, &(class_key() + "\\InprocServer32"))?.is_some(),
        "owned in-process COM server is missing"
    );
    let _apartment = Apartment::new()?;
    let api = profiles()?;
    let found = owned_profiles(&api, &record)?;
    ensure!(
        found.len() == record.languages.len(),
        "installed TSF language profiles differ from the installation record: found {found:?}, expected {:?}",
        record.languages
    );
    let mut changed = Vec::new();
    let result = (|| -> Result<()> {
        for language in found {
            // SAFETY: only this exact installed profile's current-user flag is queried.
            let before =
                unsafe { api.IsEnabledLanguageProfile(&CLSID, language, &PROFILE)? }.as_bool();
            if before != enabled {
                // Capture the old flag before the call, including a possible partial failure.
                changed.push((language, before));
                // SAFETY: this affects the caller's profile flag; it never selects a default.
                unsafe {
                    api.EnableLanguageProfile(&CLSID, language, &PROFILE, enabled)?;
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut rollback = Vec::new();
        for (language, before) in changed.into_iter().rev() {
            // SAFETY: restores this invocation's previously observed current-user flag.
            let result = unsafe { api.EnableLanguageProfile(&CLSID, language, &PROFILE, before) };
            if let Err(failure) = result {
                rollback.push(format!("{language:#06x}: {failure}"));
            }
        }
        bail!("current-user enablement failed: {error:#}; rollback failures: {rollback:?}");
    }
    println!(
        "{}",
        serde_json::json!({"event":"text_service_user_enabled","enabled":enabled,
        "scope":"current_user","record":record_path})
    );
    Ok(())
}

fn uninstall(record_path: PathBuf) -> Result<()> {
    if !record_path.is_file() {
        // Fallback when `record.json` is missing (for example `reset_service`
        // after an interrupted earlier uninstall): remove ONLY if HKLM CLSID
        // explicitly belongs to our own `PROFILE`.
        let expected_profile = format!("{PROFILE:?}");
        let clsid_owned = open(HKEY_LOCAL_MACHINE, &class_key())?
            .and_then(|key| read_string(&key, w!("AnyRemoteProfile")).ok().flatten())
            .as_deref()
            == Some(expected_profile.as_str());
        ensure!(
            clsid_owned,
            "installation record missing and HKLM CLSID is not owned by AnyRemote"
        );
        let tip_languages = installed_tip_languages()?;
        repair_cleanup_owned(&tip_languages)?;
        println!(
            "{}",
            serde_json::json!({"event":"text_service_uninstalled","record":record_path,"fallback":"owned_clsid"})
        );
        return Ok(());
    }
    let record = Record::read(&record_path)?;
    verify_owner(&record)?;
    let _apartment = Apartment::new()?;
    let registered = owned_profiles(&profiles()?, &record)?;
    cleanup(&record, &registered, &categories(), true)?;
    delete_wow64_clsid();
    println!(
        "{}",
        serde_json::json!({"event":"text_service_uninstalled","record":record_path})
    );
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().context(
        "use install --dll ABS --record NEW_JSON; ensure --dll ABS [--dll32 ABS] --record JSON; enable/disable/uninstall --record JSON",
    )?;
    let (mut dll, mut dll32, mut record) = (None, None, None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dll" => {
                ensure!(dll.is_none(), "duplicate --dll");
                dll = Some(PathBuf::from(args.next().context("--dll path missing")?));
            }
            "--dll32" => {
                ensure!(dll32.is_none(), "duplicate --dll32");
                dll32 = Some(PathBuf::from(args.next().context("--dll32 path missing")?));
            }
            "--record" => {
                ensure!(record.is_none(), "duplicate --record");
                record = Some(PathBuf::from(args.next().context("--record path missing")?));
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    let record = record.context("--record is required")?;
    match command.as_str() {
        "install" => {
            ensure!(dll32.is_none(), "--dll32 is only supported with ensure");
            install(dll.context("--dll is required")?, record)
        }
        "ensure" => ensure_installed(dll.context("--dll is required")?, dll32, record),
        "enable" | "disable" | "uninstall" => {
            ensure!(
                dll.is_none() && dll32.is_none(),
                "this operation uses its recorded DLL identity"
            );
            match command.as_str() {
                "enable" => set_enabled(record, true),
                "disable" => set_enabled(record, false),
                _ => uninstall(record),
            }
        }
        _ => bail!("unknown deployment command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Record {
        Record {
            version: 1,
            clsid: format!("{CLSID:?}"),
            profile: format!("{PROFILE:?}"),
            installation: "b6ca70f0-94af-4ce5-89be-4a98aa001001".into(),
            dll: PathBuf::from("C:\\artifacts\\text.dll"),
            languages: vec![0x0409],
        }
    }

    #[test]
    fn ownership_record_rejects_foreign_or_ambiguous_assets() {
        assert!(record().validate().is_ok());
        let mut value = record();
        value.profile = format!("{CLSID:?}");
        assert!(value.validate().is_err());
        let mut value = record();
        value.languages.push(0x0409);
        assert!(value.validate().is_err());
        let mut value = record();
        value.dll = PathBuf::from("relative.dll");
        assert!(value.validate().is_err());
        let mut value = record();
        value.installation.clear();
        assert!(value.validate().is_err());
    }

    #[test]
    fn verbatim_prefix_is_stripped_for_standard_drive_and_unc_paths() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\ProgramData\AnyRemote\tip.dll")),
            PathBuf::from(r"C:\ProgramData\AnyRemote\tip.dll")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\tip.dll")),
            PathBuf::from(r"\\server\share\tip.dll")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"C:\ProgramData\AnyRemote\tip.dll")),
            PathBuf::from(r"C:\ProgramData\AnyRemote\tip.dll")
        );
    }

    #[test]
    fn classify_ensure_state_covers_full_registration_truth_table() {
        // Clean machine -> FreshInstall.
        assert_eq!(
            classify_ensure_state(EnsureProbe {
                clsid_exists: false,
                clsid_owned: false,
                inproc_exists: false,
                tip_exists: false,
                tip_categories_complete: false,
                tip_language_count: 0,
            }),
            EnsureAction::FreshInstall
        );

        // Complete owned registration (including missing-on-disk DLL like post-rename
        // wsh-station) -> RetargetInPlace without churning CTF/HKCU.
        assert_eq!(
            classify_ensure_state(EnsureProbe {
                clsid_exists: true,
                clsid_owned: true,
                inproc_exists: true,
                tip_exists: true,
                tip_categories_complete: true,
                tip_language_count: 2,
            }),
            EnsureAction::RetargetInPlace
        );

        // Foreign CLSID -> ForeignConflict regardless of CTF\TIP state.
        for tip_exists in [false, true] {
            for tip_language_count in [0, 1] {
                assert_eq!(
                    classify_ensure_state(EnsureProbe {
                        clsid_exists: true,
                        clsid_owned: false,
                        inproc_exists: true,
                        tip_exists,
                        tip_categories_complete: true,
                        tip_language_count,
                    }),
                    EnsureAction::ForeignConflict
                );
            }
        }

        // Owned CLSID with partial/missing InprocServer32, CTF\TIP, categories,
        // or languages -> RepairAndInstall.
        for probe in [
            EnsureProbe {
                clsid_exists: true,
                clsid_owned: true,
                inproc_exists: false,
                tip_exists: true,
                tip_categories_complete: true,
                tip_language_count: 1,
            },
            EnsureProbe {
                clsid_exists: true,
                clsid_owned: true,
                inproc_exists: true,
                tip_exists: false,
                tip_categories_complete: false,
                tip_language_count: 0,
            },
            EnsureProbe {
                clsid_exists: true,
                clsid_owned: true,
                inproc_exists: true,
                tip_exists: true,
                tip_categories_complete: false,
                tip_language_count: 1,
            },
            EnsureProbe {
                clsid_exists: true,
                clsid_owned: true,
                inproc_exists: true,
                tip_exists: true,
                tip_categories_complete: true,
                tip_language_count: 0,
            },
        ] {
            assert_eq!(classify_ensure_state(probe), EnsureAction::RepairAndInstall);
        }

        // Orphaned CTF\TIP with no CLSID: repair only when our PROFILE is present,
        // refuse when unrecognized.
        assert_eq!(
            classify_ensure_state(EnsureProbe {
                clsid_exists: false,
                clsid_owned: false,
                inproc_exists: false,
                tip_exists: true,
                tip_categories_complete: false,
                tip_language_count: 1,
            }),
            EnsureAction::RepairAndInstall
        );
        assert_eq!(
            classify_ensure_state(EnsureProbe {
                clsid_exists: false,
                clsid_owned: false,
                inproc_exists: false,
                tip_exists: true,
                tip_categories_complete: false,
                tip_language_count: 0,
            }),
            EnsureAction::ForeignConflict
        );
    }
}
