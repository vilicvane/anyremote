//! Opt-in native IME tests, restricted to the lab VM. Activation may use the
//! VM's default desktop only in recorder mode. This module never injects keys;
//! the VM test harness supplies native input separately.
use anyhow::{Context, Result, ensure};
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, LibraryLoader::*, StationsAndDesktops::*, Threading::*},
        UI::{
            Input::{Ime::*, KeyboardAndMouse::*},
            TextServices::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HRESULT, Interface, s, w},
};
struct TestIme {
    manager: ITfThreadMgr,
    previous: TF_INPUTPROCESSORPROFILE,
    test_profile: TF_LANGUAGEPROFILE,
    previously_enabled: bool,
}
thread_local! { static IME: RefCell<Option<TestIme>> = const { RefCell::new(None) }; }
fn guard(hwnd: HWND) -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "system IME tests require lab VM"
    );
    unsafe {
        let mut pid = 0;
        ensure!(
            GetWindowThreadProcessId(hwnd, Some(&mut pid)) == GetCurrentThreadId()
                && pid == GetCurrentProcessId(),
            "IME test window identity"
        );
        let desktop = GetThreadDesktop(GetCurrentThreadId())?;
        let mut name = [0u16; 256];
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            None,
        )?;
        let name = String::from_utf16_lossy(
            &name[..name.iter().position(|v| *v == 0).unwrap_or(name.len())],
        );
        ensure!(
            name.starts_with("AnyRemoteValidation-")
                || (name == "Default" && std::env::args().any(|v| v == "--lab-ime-record")),
            "isolated desktop or explicit VM recorder required"
        );
    }
    Ok(())
}
pub fn activate(hwnd: HWND, language: u16) -> Result<String> {
    guard(hwnd)?;
    finish(hwnd)?;
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<String> {
            let module = LoadLibraryExW(w!("msctf.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let manager = (|| -> Result<ITfThreadMgr> {
                let export = GetProcAddress(module, s!("TF_GetThreadMgr"))
                    .context("TF_GetThreadMgr export")?;
                let get: unsafe extern "system" fn(*mut Option<ITfThreadMgr>) -> HRESULT =
                    std::mem::transmute(export);
                let mut manager = None;
                get(&mut manager).ok()?;
                manager.context("existing client TSF thread manager absent")
            })();
            let _ = FreeLibrary(module);
            let manager = manager?;
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let mut previous = TF_INPUTPROCESSORPROFILE::default();
            profiles
                .GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut previous)
                .context("save previous input profile")?;
            let legacy: ITfInputProcessorProfiles = profiles.cast()?;
            let enumeration = legacy.EnumLanguageProfiles(language)?;
            let mut selected = None;
            loop {
                let mut item = [TF_LANGUAGEPROFILE::default()];
                let mut fetched = 0;
                enumeration.Next(&mut item, &mut fetched)?;
                if fetched == 0 {
                    break;
                }
                if item[0].catid == GUID_TFCAT_TIP_KEYBOARD
                    && item[0].clsid != anyremote_ime_bridge::CLSID
                {
                    let description = legacy
                        .GetLanguageProfileDescription(
                            &item[0].clsid,
                            language,
                            &item[0].guidProfile,
                        )?
                        .to_string();
                    if description.contains("Microsoft") || description.contains("微软") {
                        let preferred = language != 0x0804
                            || description.contains("Pinyin")
                            || description.contains("拼音");
                        if selected.is_none() || preferred {
                            selected = Some((item[0], description));
                        }
                        if preferred {
                            break;
                        }
                    }
                }
            }
            let (profile, description) = selected.ok_or_else(|| {
                anyhow::anyhow!("Microsoft IME profile unavailable for {language:04x}")
            })?;
            let previously_enabled = legacy
                .IsEnabledLanguageProfile(&profile.clsid, language, &profile.guidProfile)?
                .as_bool();
            manager.Activate()?;
            IME.with(|s| {
                *s.borrow_mut() = Some(TestIme {
                    manager,
                    previous,
                    test_profile: profile,
                    previously_enabled,
                })
            });
            let _ = SetFocus(Some(hwnd));
            legacy
                .EnableLanguageProfile(&profile.clsid, language, &profile.guidProfile, true)
                .context("enable system IME profile")?;
            legacy
                .ChangeCurrentLanguage(language)
                .context("select test thread input language")?;
            profiles
                .ActivateProfile(
                    TF_PROFILETYPE_INPUTPROCESSOR,
                    language,
                    &profile.clsid,
                    &profile.guidProfile,
                    HKL::default(),
                    TF_IPPMF_FORSESSION,
                )
                .context("activate system IME profile")?;
            let context = ImmGetContext(hwnd);
            if !context.0.is_null() {
                let _ = ImmSetOpenStatus(context, true);
                let _ = ImmSetConversionStatus(context, IME_CMODE_NATIVE, IME_SMODE_NONE);
                let _ = ImmReleaseContext(hwnd, context);
            }
            let mut active = TF_INPUTPROCESSORPROFILE::default();
            profiles.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut active)?;
            let himc = ImmGetContext(hwnd);
            let mut conversion = IME_CONVERSION_MODE(0);
            let mut sentence = IME_SENTENCE_MODE(0);
            let open = ImmGetOpenStatus(himc).as_bool();
            let _ = ImmGetConversionStatus(himc, Some(&mut conversion), Some(&mut sentence));
            let _ = ImmReleaseContext(hwnd, himc);
            Ok(format!(
                "{description}; language={:04x}; HKL={:?}; HIMC={:?}; open={open}; conversion={}; focus={:?}; TSF focus={:?}",
                active.langid,
                GetKeyboardLayout(0),
                himc,
                conversion.0,
                GetFocus(),
                IME.with(|s| s
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.manager.GetFocus().ok())
                    .map(|v| v.as_raw() as usize))
            ))
        })();
        if result.is_err() {
            if IME.with(|s| s.borrow().is_some()) {
                let _ = finish(hwnd);
            } else {
                CoUninitialize();
            }
        }
        result
    }
}
pub fn key(hwnd: HWND, key: u16) -> Result<bool> {
    guard(hwnd)?;
    ensure!((1..=255).contains(&key), "invalid test key");
    let manager = IME
        .with(|s| s.borrow().as_ref().map(|s| s.manager.clone()))
        .ok_or_else(|| anyhow::anyhow!("system IME test not active"))?;
    unsafe {
        let _ = SetFocus(Some(hwnd));
        let keys: ITfKeystrokeMgr = manager.cast()?;
        let scan = MapVirtualKeyW(key as u32, MAPVK_VK_TO_VSC);
        let down = LPARAM((1 | (scan << 16)) as isize);
        let up = LPARAM(down.0 | 0xc0000000);
        let eaten = keys.TestKeyDown(WPARAM(key as usize), down)?.as_bool()
            && keys.KeyDown(WPARAM(key as usize), down)?.as_bool();
        if keys.TestKeyUp(WPARAM(key as usize), up)?.as_bool() {
            let _ = keys.KeyUp(WPARAM(key as usize), up)?;
        }
        Ok(eaten)
    }
}
pub fn open(hwnd: HWND) -> Result<String> {
    guard(hwnd)?;
    unsafe {
        let language = (GetKeyboardLayout(0).0 as usize & 0xffff) as u16;
        let context = ImmGetContext(hwnd);
        ensure!(!context.0.is_null(), "IME context absent");
        let a = ImmSetOpenStatus(context, true).as_bool();
        let mode = if language == 0x0411 {
            IME_CMODE_NATIVE | IME_CMODE_FULLSHAPE | IME_CMODE_ROMAN
        } else {
            IME_CMODE_NATIVE
        };
        let b = ImmSetConversionStatus(context, mode, IME_SMODE_NONE).as_bool();
        let mut conversion = IME_CONVERSION_MODE(0);
        let mut sentence = IME_SENTENCE_MODE(0);
        let _ = ImmGetConversionStatus(context, Some(&mut conversion), Some(&mut sentence));
        let open = ImmGetOpenStatus(context).as_bool();
        let _ = ImmReleaseContext(hwnd, context);
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let mut profile = TF_INPUTPROCESSORPROFILE::default();
        profiles.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut profile)?;
        let context_status = IME.with(|s| {
            s.borrow()
                .as_ref()
                .and_then(|s| s.manager.GetFocus().ok())
                .and_then(|d| d.GetTop().ok())
                .map(|c| {
                    let status = c.GetStatus().unwrap_or_default();
                    let cm: windows::core::Result<ITfCompartmentMgr> = c.cast();
                    let values = cm.ok().map(|cm| {
                        [
                            GUID_COMPARTMENT_KEYBOARD_DISABLED,
                            GUID_COMPARTMENT_EMPTYCONTEXT,
                        ]
                        .map(|g| {
                            cm.GetCompartment(&g)
                                .and_then(|c| c.GetValue())
                                .ok()
                                .and_then(|v| i32::try_from(&v).ok())
                        })
                    });
                    format!(
                        "dynamic={},static={},compartments={values:?}",
                        status.dwDynamicFlags, status.dwStaticFlags
                    )
                })
        });
        Ok(format!(
            "language={language:04x}, open_set={a}, conversion_set={b}, open={open}, conversion={}",
            conversion.0
        ) + &format!(
            "; type={} flags={} clsid={:?} profile={:?} context={context_status:?}",
            profile.dwProfileType, profile.dwFlags, profile.clsid, profile.guidProfile
        ))
    }
}
pub fn finish(hwnd: HWND) -> Result<()> {
    guard(hwnd)?;
    if let Some(state) = IME.with(|s| s.borrow_mut().take()) {
        unsafe {
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let p = state.previous;
            let legacy: ITfInputProcessorProfiles = profiles.cast()?;
            let result = legacy.ChangeCurrentLanguage(p.langid).and_then(|_| {
                profiles.ActivateProfile(
                    p.dwProfileType,
                    p.langid,
                    &p.clsid,
                    &p.guidProfile,
                    p.hkl,
                    TF_IPPMF_FORSESSION,
                )
            });
            let test = state.test_profile;
            let restored_enabled = legacy.EnableLanguageProfile(
                &test.clsid,
                test.langid,
                &test.guidProfile,
                state.previously_enabled,
            );
            let _ = state.manager.Deactivate();
            CoUninitialize();
            result?;
            restored_enabled?;
        }
    }
    Ok(())
}
