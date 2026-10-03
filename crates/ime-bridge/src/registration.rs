use crate::{CLSID, LANGUAGE, PROFILE, ipc::wide};
use anyhow::{Context, Result, ensure};
use std::path::Path;
use windows::{
    Win32::{
        System::{Com::*, Registry::*},
        UI::TextServices::*,
    },
    core::{PCWSTR, w},
};
pub fn install(dll: &Path) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "IME registration is restricted to the lab VM"
    );
    let path = dll.canonicalize()?;
    ensure!(path.is_file(), "IME DLL missing");
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<()> {
            let name = wide(&format!(
                "Software\\Classes\\CLSID\\{{{:?}}}\\InprocServer32",
                CLSID
            ));
            let mut key = HKEY::default();
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(name.as_ptr()),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
            .ok()
            .context("register COM class in HKLM")?;
            let p = wide(&path.to_string_lossy());
            let threading = wide("Apartment");
            let write = RegSetValueExW(
                key,
                None,
                None,
                REG_SZ,
                Some(std::slice::from_raw_parts(p.as_ptr().cast(), p.len() * 2)),
            )
            .ok()
            .and_then(|_| {
                RegSetValueExW(
                    key,
                    w!("ThreadingModel"),
                    None,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(
                        threading.as_ptr().cast(),
                        threading.len() * 2,
                    )),
                )
                .ok()
            });
            let _ = RegCloseKey(key);
            write.context("write COM registration")?;
            let profiles: ITfInputProcessorProfiles =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            profiles
                .Register(&CLSID)
                .context("register TSF processor")?;
            let mut languages =
                std::collections::BTreeSet::from([LANGUAGE, 0x0804, 0x0404, 0x0411, 0x0412]);
            let mut installed = std::ptr::null_mut();
            let mut count = 0;
            if profiles.GetLanguageList(&mut installed, &mut count).is_ok() && !installed.is_null()
            {
                if count <= 1024 {
                    languages.extend(std::slice::from_raw_parts(installed, count as usize));
                }
                CoTaskMemFree(Some(installed.cast()));
            }
            for language in languages {
                profiles
                    .AddLanguageProfile(
                        &CLSID,
                        language,
                        &PROFILE,
                        &"AnyRemote input proxy".encode_utf16().collect::<Vec<_>>(),
                        &path.to_string_lossy().encode_utf16().collect::<Vec<_>>(),
                        0,
                    )
                    .context("add language profile")?;
                profiles
                    .EnableLanguageProfile(&CLSID, language, &PROFILE, true)
                    .context("enable profile")?;
            }
            let categories: ITfCategoryMgr =
                CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)?;
            for cat in [
                GUID_TFCAT_TIP_KEYBOARD,
                GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
                GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
                GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
            ] {
                categories.RegisterCategory(&CLSID, &cat, &CLSID)?;
            }
            Ok(())
        })();
        CoUninitialize();
        result
    }
}
pub fn uninstall() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "IME registration is restricted to the lab VM"
    );
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<()> {
            let categories: ITfCategoryMgr =
                CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)?;
            for cat in [
                GUID_TFCAT_TIP_KEYBOARD,
                GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
                GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
                GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
            ] {
                categories.UnregisterCategory(&CLSID, &cat, &CLSID)?;
            }
            let profiles: ITfInputProcessorProfiles =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            profiles.Unregister(&CLSID)?;
            RegDeleteTreeW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(wide(&format!("Software\\Classes\\CLSID\\{{{:?}}}", CLSID)).as_ptr()),
            )
            .ok()?;
            Ok(())
        })();
        CoUninitialize();
        result
    }
}
