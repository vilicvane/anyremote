//! VM-only comparison of fresh-process DWM bitmap calls and DPI contexts.
//!
//! These hidden windows are deliberately not registered with Explorer. There is
//! no Shell bitmap request, so this control cannot establish the requested size
//! accepted by a real taskbar thumbnail. It isolates the per-process/DPI state
//! from the already-running source fixture without changing that fixture.
use anyhow::{Result, ensure};
use anyremote_taskbar_tabs_probe::bitmap::fixture_image;
use serde_json::json;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Dwm::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{BOOL, w},
};

struct DpiScope(DPI_AWARENESS_CONTEXT);

impl Drop for DpiScope {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn hr(result: &windows::core::Result<()>) -> i32 {
    result.as_ref().err().map_or(0, |error| error.code().0)
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, word, long) }
}

fn main() -> Result<()> {
    ensure!(
        std::env::var("COMPUTERNAME").unwrap_or_default() == "ANYREMOTE-LAB",
        "This experiment runs only in the dedicated ANYREMOTE-LAB VM"
    );
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        ensure!(!previous.0.is_null(), "set PMv2 context");
        let _process_thread = DpiScope(previous);
        let module = GetModuleHandleW(None)?;
        ensure!(
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module.into(),
                lpszClassName: w!("AnyRemote.DwmThumbnailDiagnostics"),
                ..Default::default()
            }) != 0,
            "register diagnostic class"
        );
        let composition = DwmIsCompositionEnabled();
        println!(
            "{}",
            json!({
                "event":"process", "pid":std::process::id(),
                "composition_enabled":composition.as_ref().ok().map(|value|value.as_bool()),
                "composition_hr":composition.err().map_or(0,|error|error.code().0),
                "system_dpi":GetDpiForSystem(),
                "contract":"direct API calls without real Shell size request"
            })
        );
        for (position, x, y) in [("offscreen", -32000, -32000), ("onmonitor", 200, 200)] {
            let window = Window(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("AnyRemote.DwmThumbnailDiagnostics"),
                w!("Hidden thumbnail diagnostics"),
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                x,
                y,
                10,
                10,
                None,
                None,
                Some(module.into()),
                None,
            )?);
            let yes = BOOL(1);
            for attribute in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
                let result = DwmSetWindowAttribute(
                    window.0,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                );
                println!(
                    "{}",
                    json!({"event":"attribute","position":position,"attribute":attribute.0,"hr":hr(&result)})
                );
            }
            for (context_name, context) in [
                ("pmv2", DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2),
                ("unaware", DPI_AWARENESS_CONTEXT_UNAWARE),
                ("system", DPI_AWARENESS_CONTEXT_SYSTEM_AWARE),
            ] {
                let previous = SetThreadDpiAwarenessContext(context);
                ensure!(!previous.0.is_null(), "set diagnostic call context");
                let _call_context = DpiScope(previous);
                let invalidate = DwmInvalidateIconicBitmaps(window.0);
                println!(
                    "{}",
                    json!({
                        "event":"context", "position":position,"context":context_name,
                        "window_dpi":GetDpiForWindow(window.0),"system_dpi":GetDpiForSystem(),
                        "invalidate_hr":hr(&invalidate),"visible":IsWindowVisible(window.0).as_bool(),
                        "awareness":GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()).0
                    })
                );
                for (width, height) in [(160, 100), (200, 108), (300, 160), (400, 215)] {
                    let bitmap = fixture_image(0, 0, width, height).bitmap()?;
                    let thumbnail = DwmSetIconicThumbnail(window.0, bitmap.0, 0);
                    let peek = DwmSetIconicLivePreviewBitmap(window.0, bitmap.0, None, 0);
                    println!(
                        "{}",
                        json!({
                            "event":"bitmap","position":position,"context":context_name,
                            "width":width,"height":height,"thumbnail_hr":hr(&thumbnail),"peek_hr":hr(&peek)
                        })
                    );
                }
            }
        }
    }
    Ok(())
}
