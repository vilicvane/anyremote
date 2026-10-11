//! The APP hosting our hook need not opt into Common Controls v6.
#![cfg(windows)]

use std::{path::PathBuf, ptr};
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleFileNameW, GetModuleHandleExW, GetProcAddress,
            LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        },
    },
    core::{PCWSTR, s, w},
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetErrorMode(mode: u32) -> u32;
}

/// Resolve an already-bound named IAT entry; this also checks which Common
/// Controls implementation the DLL's actual static imports use.
unsafe fn imported_function(module: HMODULE, wanted: &[u8]) -> usize {
    unsafe {
        let base = module.0 as *const u8;
        let pe = base.add(ptr::read_unaligned(base.add(0x3c).cast::<u32>()) as usize);
        let optional = pe.add(24);
        assert_eq!(ptr::read_unaligned(optional.cast::<u16>()), 0x20b);
        let imports = ptr::read_unaligned(optional.add(120).cast::<u32>()) as usize;
        let mut descriptor = base.add(imports);
        while ptr::read_unaligned(descriptor.add(12).cast::<u32>()) != 0 {
            let names = ptr::read_unaligned(descriptor.cast::<u32>()) as usize;
            let bindings = ptr::read_unaligned(descriptor.add(16).cast::<u32>()) as usize;
            let mut index = 0;
            loop {
                let name = ptr::read_unaligned(base.add(names + index * 8).cast::<u64>());
                if name == 0 {
                    break;
                }
                if name & (1 << 63) == 0 {
                    let entry = std::ffi::CStr::from_ptr(base.add(name as usize + 2).cast());
                    if entry.to_bytes() == wanted {
                        return ptr::read_unaligned(base.add(bindings + index * 8).cast::<usize>());
                    }
                }
                index += 1;
            }
            descriptor = descriptor.add(20);
        }
        panic!("named import not found");
    }
}

#[test]
#[cfg(target_pointer_width = "64")]
fn dll_uses_its_own_v6_dependency_inside_an_unmanifested_process() {
    // Cargo does not build a standalone cdylib for an integration-test target.
    // Build it explicitly, including on clean test runs, instead of depending on
    // a DLL left by an earlier manual release build.
    let target = std::env::current_exe().unwrap();
    let profile = target.parent().unwrap().parent().unwrap();
    let mut build = std::process::Command::new(env!("CARGO"));
    build
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--package",
            "anyremote-window-agent",
            "--lib",
            "--target-dir",
        ])
        .arg(profile.parent().unwrap());
    if profile.file_name().unwrap() == "release" {
        build.arg("--release");
    }
    assert!(build.status().expect("build the isolated DLL").success());
    unsafe {
        // A missing import must fail the test instead of opening a loader error
        // dialog and blocking a test runner indefinitely.
        let previous_error_mode = SetErrorMode(0x1 | 0x8000);
        let legacy = LoadLibraryExW(w!("comctl32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .expect("load the APP's default Common Controls");
        assert!(GetProcAddress(legacy, s!("GetWindowSubclass")).is_none());

        let dll: PathBuf = target.parent().unwrap().join("anyremote_window_agent.dll");
        let wide: Vec<u16> = dll
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        let loaded = LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        );
        SetErrorMode(previous_error_mode);
        let loaded = loaded.expect("DLL must load without an APP-level v6 manifest");
        assert!(GetProcAddress(loaded, s!("AnyRemoteWindowHook")).is_some());
        let function = imported_function(loaded, b"GetWindowSubclass");
        let mut dependency = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(function as *const u16),
            &mut dependency,
        )
        .unwrap();
        assert_ne!(
            dependency, legacy,
            "the DLL must not bind to the APP's v5 copy"
        );
        assert!(GetProcAddress(dependency, s!("GetWindowSubclass")).is_some());
        let mut path = [0u16; 1024];
        let count = GetModuleFileNameW(Some(dependency), &mut path) as usize;
        assert!(
            String::from_utf16_lossy(&path[..count]).contains("\\6.0.")
                || String::from_utf16_lossy(&path[..count]).contains("_6.0.")
        );
        // Loading our DLL must not mutate the APP's own activation context.
        let still_legacy =
            LoadLibraryExW(w!("comctl32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap();
        assert_eq!(legacy, still_legacy);
        FreeLibrary(still_legacy).unwrap();
        FreeLibrary(loaded).unwrap();
        FreeLibrary(legacy).unwrap();
    }
}
