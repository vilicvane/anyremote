//! Out-of-process UI Automation inspection for WinUI 3 / XAML Islands input
//! sites (`InputSiteWindowClass`, `Windows.UI.Input.InputSite.WindowClass`,
//! `Windows.UI.Core.CoreWindow`) whose text controls use CoreText / TSF3 rather
//! than classic TSF1 `ITfContext` on the application UI thread.
//!
//! All COM/UIA calls run exclusively on the host's out-of-process text worker
//! thread (MTA), never inside the target application's UI thread.
use anyremote_text::Context;
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId,
                UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_ValuePatternId,
            },
            WindowsAndMessaging::GetClassNameW,
        },
    },
    core::Interface,
};

pub(crate) fn is_input_site_class(class_lower: &str) -> bool {
    matches!(
        class_lower,
        "inputsitewindowclass"
            | "windows.ui.input.inputsite.windowclass"
            | "windows.ui.core.corewindow"
            | "microsoft.ui.content.desktopchildsitebridge"
            | "windows.ui.composition.desktopwindowcontentbridge"
    )
}

pub(crate) fn is_input_site_hwnd(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut name = [0u16; 128];
    // SAFETY: GetClassNameW only reads class metadata for the window handle.
    let len = unsafe { GetClassNameW(hwnd, &mut name) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&name[..len as usize]).to_ascii_lowercase();
    is_input_site_class(&class)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiaFocus {
    Editable { rect: Option<[i32; 4]> },
    Sensitive,
    ReadOnly,
    NotEditable,
}

pub(crate) struct UiaClient {
    automation: Option<IUIAutomation>,
    com_initialized: bool,
}

impl UiaClient {
    pub(crate) fn new() -> Self {
        // SAFETY: Initialize MTA on this dedicated text worker thread; balanced in Drop.
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_hr.is_ok();
        // SAFETY: CUIAutomation is a standard in-proc out-of-process UIA proxy.
        let automation = unsafe {
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };
        Self {
            automation,
            com_initialized,
        }
    }

    pub(crate) fn probe_focused(&self, target_pid: u32, focus_hwnd: HWND) -> Option<UiaFocus> {
        if !is_input_site_hwnd(focus_hwnd) {
            return None;
        }
        self.probe_focused_any(target_pid)
    }

    pub(crate) fn probe_focused_any(&self, target_pid: u32) -> Option<UiaFocus> {
        let automation = self.automation.as_ref()?;
        // SAFETY: Out-of-process UIA queries on the worker MTA thread.
        unsafe {
            let element = automation.GetFocusedElement().ok()?;
            let pid = element.CurrentProcessId().ok()?;
            if pid as u32 != target_pid {
                return Some(UiaFocus::NotEditable);
            }
            if !element.CurrentIsEnabled().ok()?.as_bool() {
                return Some(UiaFocus::ReadOnly);
            }
            if element.CurrentIsPassword().ok()?.as_bool() {
                return Some(UiaFocus::Sensitive);
            }
            let control_type = element.CurrentControlType().ok()?;
            let is_edit_or_doc =
                control_type == UIA_EditControlTypeId || control_type == UIA_DocumentControlTypeId;
            let is_combo = control_type == UIA_ComboBoxControlTypeId;
            if !is_edit_or_doc && !is_combo {
                return Some(UiaFocus::NotEditable);
            }
            let value_pattern = element
                .GetCurrentPattern(UIA_ValuePatternId)
                .ok()
                .and_then(|p| p.cast::<IUIAutomationValuePattern>().ok());
            if let Some(vp) = &value_pattern {
                if vp.CurrentIsReadOnly().ok().is_some_and(|ro| ro.as_bool()) {
                    return Some(UiaFocus::ReadOnly);
                }
            } else if is_combo {
                // Non-editable drop-down ComboBox without ValuePattern.
                return Some(UiaFocus::NotEditable);
            }
            let rect = element.CurrentBoundingRectangle().ok().and_then(valid_rect);
            Some(UiaFocus::Editable { rect })
        }
    }

    pub(crate) fn augment_context(
        &self,
        target_pid: u32,
        focus_hwnd: Option<HWND>,
        context: &mut Context,
    ) {
        if context.read_only || context.sensitive {
            return;
        }
        // WinUI 3 / XAML Islands TSF contexts (e.g. Win11 File Explorer Search
        // Box and Address Bar) often report clipped or empty GetTextExt rects.
        // Fall back to UIA's focused control bounding rect so the local IME
        // candidate window still opens right under the text box.
        if context.supported || context.can_insert {
            if context.caret.is_none() || context.clipped {
                if let Some(UiaFocus::Editable { rect: Some(rect) }) =
                    self.probe_focused_any(target_pid)
                {
                    context.caret = Some(rect);
                    context.clipped = false;
                }
            }
            return;
        }
        let focus = focus_hwnd
            .filter(|h| !h.0.is_null())
            .or_else(|| (context.hwnd != 0).then_some(HWND(context.hwnd as usize as *mut _)));
        let Some(focus) = focus else {
            return;
        };
        let Some(probed) = self.probe_focused(target_pid, focus) else {
            return;
        };
        match probed {
            UiaFocus::Editable { rect } => {
                context.hwnd = focus.0 as u64;
                context.can_insert = true;
                context.caret = rect;
                context.clipped = rect.is_none();
                context.detail = "Unicode input available; native composition unavailable".into();
            }
            UiaFocus::Sensitive => {
                context.sensitive = true;
                context.can_insert = false;
                context.caret = None;
                context.detail = "protected input".into();
            }
            UiaFocus::ReadOnly => {
                context.read_only = true;
                context.can_insert = false;
                context.caret = None;
                context.detail = "read-only control".into();
            }
            UiaFocus::NotEditable => {}
        }
    }
}

impl Drop for UiaClient {
    fn drop(&mut self) {
        self.automation = None;
        if self.com_initialized {
            // SAFETY: Balances the matching CoInitializeEx on this same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn valid_rect(rect: RECT) -> Option<[i32; 4]> {
    (rect.right > rect.left && rect.bottom > rect.top).then_some([
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_winui_and_core_window_input_sites() {
        assert!(is_input_site_class("inputsitewindowclass"));
        assert!(is_input_site_class(
            "windows.ui.input.inputsite.windowclass"
        ));
        assert!(is_input_site_class("windows.ui.core.corewindow"));
        assert!(!is_input_site_class("directuihwnd"));
        assert!(!is_input_site_class("edit"));
    }

    #[test]
    fn valid_rect_rejects_empty_or_inverted_bounds() {
        assert_eq!(
            valid_rect(RECT {
                left: 635,
                top: 279,
                right: 1278,
                bottom: 311,
            }),
            Some([635, 279, 1278, 311])
        );
        assert_eq!(
            valid_rect(RECT {
                left: 100,
                top: 100,
                right: 100,
                bottom: 120,
            }),
            None
        );
    }
}
