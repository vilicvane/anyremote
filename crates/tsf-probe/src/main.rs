use anyhow::{Result, ensure};
use anyremote_tsf_agent::{ipc::Mapping, message};
use clap::Parser;
use std::{
    mem::transmute,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::*, Threading::*},
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, s},
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    pid: u32,
    #[arg(long)]
    hwnd: usize,
    #[arg(long)]
    dll: PathBuf,
    #[arg(long)]
    out: PathBuf,
    /// Only use with synthetic lab content; normally no text is returned.
    #[arg(long)]
    include_test_text: bool,
}
struct Hook {
    hook: HHOOK,
    module: HMODULE,
}
impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWindowsHookEx(self.hook);
            let _ = FreeLibrary(self.module);
        }
    }
}
fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
        "Dedicated VM only"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let hwnd = HWND(args.hwnd as *mut _);
        let mut actual = 0;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut actual));
        ensure!(
            tid != 0 && actual == args.pid,
            "target window identity changed"
        );
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, args.pid)?;
        let mut target = Default::default();
        let mut current = Default::default();
        let checked = IsWow64Process2(process, &mut target, None)
            .and_then(|_| IsWow64Process2(GetCurrentProcess(), &mut current, None));
        let _ = CloseHandle(process);
        checked?;
        ensure!(target == current, "same-bitness probe required");
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        let map = Mapping::create(
            &Mapping::name(std::process::id(), nonce),
            args.pid,
            tid,
            args.include_test_text,
        )?;
        let path: Vec<u16> = args
            .dll
            .canonicalize()?
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let module = LoadLibraryExW(
            PCWSTR(path.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )?;
        let attached = (|| -> Result<HHOOK> {
            let proc = GetProcAddress(module, s!("AnyRemoteTsfProbeHook"))
                .ok_or_else(windows::core::Error::from_thread)?;
            Ok(SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
                >(proc)),
                Some(HINSTANCE(module.0)),
                tid,
            )?)
        })();
        let hook = match attached {
            Ok(h) => Hook { hook: h, module },
            Err(e) => {
                let _ = FreeLibrary(module);
                return Err(e);
            }
        };
        ensure!(
            SendMessageTimeoutW(
                hwnd,
                message(),
                WPARAM(std::process::id() as usize),
                LPARAM(nonce as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                3000,
                None
            )
            .0 != 0,
            "TSF request timed out; do not infer absence of TSF"
        );
        let value = map.read()?;
        drop(hook);
        std::fs::write(&args.out, serde_json::to_vec_pretty(&value)?)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}
