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

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1
                && self.clsid == format!("{CLSID:?}")
                && self.profile == format!("{PROFILE:?}"),
            "record belongs to another component/profile"
        );
        ensure!(
            self.installation.len() == 36
                && self.installation.bytes().enumerate().all(|(i, c)| {
                    if [8, 13, 18, 23].contains(&i) {
                        c == b'-'
                    } else {
                        c.is_ascii_hexdigit()
                    }
                }),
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

fn open(hive: HKEY, path: &str) -> Result<Option<Key>> {
    let mut result = HKEY::default();
    // SAFETY: the path is terminated and the output points to live storage.
    let status = unsafe {
        RegOpenKeyExW(
            hive,
            PCWSTR(wide(path).as_ptr()),
            None,
            KEY_READ,
            &mut result,
        )
    };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }
    status.ok()?;
    Ok(Some(Key(result)))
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
    ensure!(dll.is_absolute(), "--dll must be an absolute path");
    let dll = strip_verbatim_prefix(dll.canonicalize().context("resolve TIP DLL")?);
    ensure!(dll.is_file(), "TIP DLL is not a file");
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
    println!(
        "{}",
        serde_json::json!({"event":"text_service_installed","scope":"machine_component",
        "dll":record.dll,"profile":record.profile,"record":record_path})
    );
    Ok(())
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
    let record = Record::read(&record_path)?;
    verify_owner(&record)?;
    let _apartment = Apartment::new()?;
    let registered = owned_profiles(&profiles()?, &record)?;
    cleanup(&record, &registered, &categories(), true)?;
    println!(
        "{}",
        serde_json::json!({"event":"text_service_uninstalled","record":record_path})
    );
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().context(
        "use install --dll ABS --record NEW_JSON; enable/disable/uninstall --record JSON",
    )?;
    let (mut dll, mut record) = (None, None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dll" => {
                ensure!(dll.is_none(), "duplicate --dll");
                dll = Some(PathBuf::from(args.next().context("--dll path missing")?));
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
        "install" => install(dll.context("--dll is required")?, record),
        "enable" | "disable" | "uninstall" => {
            ensure!(
                dll.is_none(),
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
}
