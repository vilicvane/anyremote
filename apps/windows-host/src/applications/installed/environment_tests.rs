//! Standard ShellLink saves the real environment target before any mutation.
//! Negative blocks belong only to this fixture; no target is ever launched.
use super::*;
use windows::Win32::UI::Shell::{IShellLinkDataList, IShellLinkW, ShellLink};

const ENV_FLAGS: u32 = 0x02000300;

fn write_link(path: &Path, target: &str, directory: &str, arguments: &str) -> Vec<u8> {
    // SAFETY: caller initialized a fresh test-thread apartment. Only self-owned
    // local fixtures are set as targets; all objects are dropped before return.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
        link.SetPath(PCWSTR(wide(target.as_ref()).as_ptr()))
            .unwrap();
        link.SetWorkingDirectory(PCWSTR(wide(directory.as_ref()).as_ptr()))
            .unwrap();
        link.SetArguments(PCWSTR(wide(arguments.as_ref()).as_ptr()))
            .unwrap();
        let data: IShellLinkDataList = link.cast().unwrap();
        data.SetFlags(data.GetFlags().unwrap() | ENV_FLAGS).unwrap();
        let persist: IPersistFile = link.cast().unwrap();
        persist
            .Save(PCWSTR(wide(path.as_os_str()).as_ptr()), true)
            .unwrap();
    }
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        u32::from_le_bytes(bytes[20..24].try_into().unwrap()) & ENV_FLAGS,
        ENV_FLAGS
    );
    environment_offset(&bytes);
    bytes
}

fn environment_offset(bytes: &[u8]) -> usize {
    let signatures: Vec<_> = bytes
        .windows(8)
        .enumerate()
        .filter_map(|(index, window)| {
            (window == [0x14, 0x03, 0, 0, 1, 0, 0, 0xA0]).then_some(index)
        })
        .collect();
    assert_eq!(
        signatures.len(),
        1,
        "one actual EnvironmentVariableDataBlock"
    );
    assert!(signatures[0] + 0x314 <= bytes.len());
    signatures[0]
}

fn target_block(original: &[u8], target: &str, unicode: bool) -> Vec<u8> {
    let mut bytes = original.to_vec();
    let offset = environment_offset(&bytes);
    bytes[offset + 8..offset + 0x314].fill(0);
    if unicode {
        let units: Vec<_> = target.encode_utf16().collect();
        assert!(units.len() < 260);
        for (index, unit) in units.into_iter().enumerate() {
            bytes[offset + 268 + index * 2..offset + 270 + index * 2]
                .copy_from_slice(&unit.to_le_bytes());
        }
    } else {
        assert!(target.is_ascii() && target.len() < 260);
        bytes[offset + 8..offset + 8 + target.len()].copy_from_slice(target.as_bytes());
    }
    bytes
}

#[test]
fn actual_environment_target_and_working_directory_are_expanded_without_resolution() {
    std::thread::spawn(|| {
        let files = Files::new();
        let target = files.executable("environment.exe");
        let directory = format!("%TEMP%\\{}", files.0.file_name().unwrap().to_str().unwrap());
        let template = format!("{directory}\\environment.exe");
        let path = files.0.join("Environment.lnk");
        // SAFETY: fresh dedicated test thread; matching uninitialize below.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let bytes = write_link(&path, &template, &directory, "");
        // SAFETY: all generator COM interfaces have been dropped on this thread.
        unsafe {
            CoUninitialize();
        }
        let (actual, working) = shortcuts::read_test_link(&path).unwrap();
        assert_eq!(
            local::canonical(&actual, false),
            local::canonical(&target, false)
        );
        assert_eq!(
            local::canonical(working.as_ref().unwrap(), true),
            local::canonical(&files.0, true)
        );
        // Legacy ANSI-only data uses the actual current Windows code page.
        std::fs::write(&path, target_block(&bytes, &template, false)).unwrap();
        let (actual, _) = shortcuts::read_test_link(&path).unwrap();
        assert_eq!(
            local::canonical(&actual, false),
            local::canonical(&target, false)
        );
    })
    .join()
    .unwrap();
}

#[test]
fn environment_flags_never_fall_back_from_missing_remote_or_unauthorized_targets() {
    std::thread::spawn(|| {
        let files = Files::new();
        files.executable("environment.exe");
        let directory = format!("%TEMP%\\{}", files.0.file_name().unwrap().to_str().unwrap());
        let template = format!("{directory}\\environment.exe");
        let path = files.0.join("Environment.lnk");
        // SAFETY: dedicated fresh test thread, balanced after generator returns.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        let bytes = write_link(&path, &template, &directory, "");
        let argument_path = files.0.join("Arguments.lnk");
        write_link(&argument_path, &template, &directory, "--do-not-drop");
        let bad_directory_path = files.0.join("Directory.lnk");
        write_link(
            &bad_directory_path,
            &template,
            "%ANYREMOTE_UNDEFINED_DIRECTORY%",
            "",
        );
        // SAFETY: all COM creation interfaces are gone; balance this thread.
        unsafe {
            CoUninitialize();
        }
        assert!(shortcuts::read_test_link(&argument_path).is_none());
        assert!(shortcuts::read_test_link(&bad_directory_path).is_none());
        for target in [
            "",
            "%ANYREMOTE_UNDEFINED_TARGET%\\environment.exe",
            r"\\uncontacted.invalid\share\app.exe",
            "relative.exe",
            r"C:\app.exe --argument",
        ] {
            std::fs::write(&path, target_block(&bytes, target, true)).unwrap();
            assert!(shortcuts::read_test_link(&path).is_none(), "{target:?}");
        }
        let offset = environment_offset(&bytes);
        let mut missing = bytes.clone();
        missing.drain(offset..offset + 0x314);
        std::fs::write(&path, missing).unwrap();
        assert!(shortcuts::read_test_link(&path).is_none());
        for denied in [0x1000, 0x2000, 0x20000, 0x00100000] {
            let mut denied_bytes = bytes.clone();
            let flags = u32::from_le_bytes(denied_bytes[20..24].try_into().unwrap()) | denied;
            denied_bytes[20..24].copy_from_slice(&flags.to_le_bytes());
            std::fs::write(&path, denied_bytes).unwrap();
            assert!(
                shortcuts::read_test_link(&path).is_none(),
                "flags={flags:08X}"
            );
        }
        assert!(environment::expand(&"x".repeat(32767)).is_none());
        assert!(environment::expand("a\0b").is_none());
        assert!(environment::expand("%ANYREMOTE_UNDEFINED_TARGET%").is_none());
    })
    .join()
    .unwrap();
}
