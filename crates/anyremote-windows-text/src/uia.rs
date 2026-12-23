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
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Ole::{
                SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
                SafeArrayUnaccessData,
            },
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
                IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
                UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
                UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
                UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId,
                UIA_ScrollBarControlTypeId, UIA_SliderControlTypeId, UIA_TabItemControlTypeId,
                UIA_TextEditPatternId, UIA_TextPatternId, UIA_ThumbControlTypeId,
                UIA_TreeItemControlTypeId, UIA_ValuePatternId,
            },
            WindowsAndMessaging::{GA_ROOT, GetAncestor, GetClassNameW, GetWindowThreadProcessId},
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
    Editable {
        rect: Option<[i32; 4]>,
    },
    /// Foreground window/pane/custom canvas with no UIA Edit/Document tree
    /// (for example Qt/Skia/Direct2D/Terminal apps such as WeChat) that is
    /// neither password-protected nor read-only and accepts committed Unicode.
    CustomCanvas,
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

    pub(crate) fn probe_focused_any(
        &self,
        root_hwnd: HWND,
        target_pid: u32,
        focus_hwnd: Option<HWND>,
    ) -> Option<UiaFocus> {
        let automation = self.automation.as_ref()?;
        // SAFETY: Out-of-process UIA queries on the worker MTA thread.
        unsafe {
            let element = automation.GetFocusedElement().ok()?;
            let pid = element.CurrentProcessId().ok()? as u32;
            let focus_pid = focus_hwnd
                .filter(|h| !h.0.is_null())
                .map(|h| {
                    let mut p = 0u32;
                    GetWindowThreadProcessId(h, Some(&mut p));
                    p
                })
                .unwrap_or(0);
            let same_root = element
                .CurrentNativeWindowHandle()
                .ok()
                .filter(|h| !h.0.is_null())
                .is_some_and(|h| GetAncestor(h, GA_ROOT) == root_hwnd);
            if pid != target_pid && (focus_pid == 0 || pid != focus_pid) && !same_root {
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
            let rect = caret_rect_from_text_pattern(&element)
                .or_else(|| element.CurrentBoundingRectangle().ok().and_then(valid_rect));
            Some(UiaFocus::Editable { rect })
        }
    }

    /// Out-of-process editability probe for commit-only Unicode input when
    /// native TSF1 composition is unavailable. Distinguishes editable controls,
    /// custom-rendered canvases (Qt/Skia/Terminal/WeChat), explicit non-text
    /// interactive widgets, read-only controls, and password fields.
    pub(crate) fn probe_focused_for_unicode(
        &self,
        root_hwnd: HWND,
        target_pid: u32,
        focus_hwnd: Option<HWND>,
        has_win32_caret: bool,
    ) -> Option<UiaFocus> {
        let automation = self.automation.as_ref()?;
        // SAFETY: Out-of-process UIA queries on the worker MTA thread.
        unsafe {
            let element = automation.GetFocusedElement().ok()?;
            let pid = element.CurrentProcessId().ok()? as u32;
            let focus_pid = focus_hwnd
                .filter(|h| !h.0.is_null())
                .map(|h| {
                    let mut p = 0u32;
                    GetWindowThreadProcessId(h, Some(&mut p));
                    p
                })
                .unwrap_or(0);
            let same_root = element
                .CurrentNativeWindowHandle()
                .ok()
                .filter(|h| !h.0.is_null())
                .is_some_and(|h| GetAncestor(h, GA_ROOT) == root_hwnd);
            if pid != target_pid && (focus_pid == 0 || pid != focus_pid) && !same_root {
                return Some(UiaFocus::NotEditable);
            }
            if !element.CurrentIsEnabled().ok()?.as_bool() {
                return Some(UiaFocus::ReadOnly);
            }
            if element.CurrentIsPassword().ok()?.as_bool() {
                return Some(UiaFocus::Sensitive);
            }
            let value_pattern = element
                .GetCurrentPattern(UIA_ValuePatternId)
                .ok()
                .and_then(|p| p.cast::<IUIAutomationValuePattern>().ok());
            if let Some(vp) = &value_pattern
                && vp.CurrentIsReadOnly().ok().is_some_and(|ro| ro.as_bool())
            {
                return Some(UiaFocus::ReadOnly);
            }
            let has_text_edit = element.GetCurrentPattern(UIA_TextEditPatternId).is_ok();
            let control_type = element.CurrentControlType().ok()?;
            if control_type == UIA_EditControlTypeId
                || (control_type == UIA_ComboBoxControlTypeId && value_pattern.is_some())
                || (control_type == UIA_DocumentControlTypeId
                    && (value_pattern.is_some()
                        || has_text_edit
                        || has_win32_caret
                        || focus_hwnd.is_some_and(is_input_site_hwnd)
                        || caret_rect_from_text_pattern(&element).is_some()))
                || has_text_edit
            {
                let rect = caret_rect_from_text_pattern(&element)
                    .or_else(|| element.CurrentBoundingRectangle().ok().and_then(valid_rect));
                return Some(UiaFocus::Editable { rect });
            }
            if is_explicit_non_text_control(control_type) {
                return Some(UiaFocus::NotEditable);
            }
            // Custom-rendered surfaces (Pane, Window, Custom, Group, Text, or
            // WebView Document panes) may host their own IME-aware text inputs
            // without exposing UIA Edit controls (for example Qt/Skia apps such
            // as WeChat, terminals, or custom editors). Allow Unicode commit
            // when neither password nor read-only.
            Some(UiaFocus::CustomCanvas)
        }
    }

    pub(crate) fn augment_context(
        &self,
        root_hwnd: HWND,
        target_pid: u32,
        focus_hwnd: Option<HWND>,
        win32_caret: Option<[i32; 4]>,
        context: &mut Context,
    ) {
        if context.read_only || context.sensitive {
            return;
        }
        // WinUI 3 / XAML Islands TSF contexts (e.g. Win11 File Explorer Search
        // Box and Address Bar) often report clipped or empty GetTextExt rects.
        // Fall back to Win32 caret or UIA's focused control bounding rect so
        // the local IME candidate window still opens right under the text box.
        if context.supported || context.can_insert {
            if context.caret.is_none() || context.clipped {
                let fallback = win32_caret.or_else(|| {
                    match self.probe_focused_any(root_hwnd, target_pid, focus_hwnd) {
                        Some(UiaFocus::Editable { rect }) => rect,
                        _ => None,
                    }
                });
                if let Some(rect) = fallback {
                    context.caret = Some(rect);
                    context.clipped = false;
                }
            }
            return;
        }
        let focus = focus_hwnd
            .filter(|h| !h.0.is_null())
            .or_else(|| (context.hwnd != 0).then_some(HWND(context.hwnd as usize as *mut _)));
        let probed =
            self.probe_focused_for_unicode(root_hwnd, target_pid, focus, win32_caret.is_some());
        match probed {
            Some(UiaFocus::Editable { rect }) => {
                if let Some(focus) = focus {
                    context.hwnd = focus.0 as u64;
                }
                context.can_insert = true;
                context.caret = win32_caret.or(rect);
                context.clipped = context.caret.is_none();
                context.detail = "Unicode input available; native composition unavailable".into();
            }
            Some(UiaFocus::CustomCanvas) | None => {
                if let Some(focus) = focus {
                    context.hwnd = focus.0 as u64;
                }
                context.can_insert = true;
                context.caret = win32_caret;
                context.clipped = context.caret.is_none();
                context.detail = "Unicode input available; native composition unavailable".into();
            }
            Some(UiaFocus::Sensitive) => {
                context.sensitive = true;
                context.can_insert = false;
                context.caret = None;
                context.detail = "protected input".into();
            }
            Some(UiaFocus::ReadOnly) => {
                context.read_only = true;
                context.can_insert = false;
                context.caret = None;
                context.detail = "read-only control".into();
            }
            Some(UiaFocus::NotEditable) => {
                if let Some(caret) = win32_caret {
                    if let Some(focus) = focus {
                        context.hwnd = focus.0 as u64;
                    }
                    context.can_insert = true;
                    context.caret = Some(caret);
                    context.clipped = false;
                    context.detail =
                        "Unicode input available; native composition unavailable".into();
                }
            }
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

fn is_explicit_non_text_control(
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
) -> bool {
    [
        UIA_ButtonControlTypeId,
        UIA_CheckBoxControlTypeId,
        UIA_RadioButtonControlTypeId,
        UIA_MenuItemControlTypeId,
        UIA_ScrollBarControlTypeId,
        UIA_SliderControlTypeId,
        UIA_ThumbControlTypeId,
        UIA_HyperlinkControlTypeId,
        UIA_TabItemControlTypeId,
        UIA_HeaderItemControlTypeId,
        UIA_TreeItemControlTypeId,
        UIA_ListItemControlTypeId,
        UIA_ImageControlTypeId,
    ]
    .contains(&control_type)
}

fn valid_rect(rect: RECT) -> Option<[i32; 4]> {
    (rect.right > rect.left && rect.bottom > rect.top).then_some([
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
    ])
}

/// Convert UIA `GetBoundingRectangles` `[x, y, width, height]` doubles into a
/// screen-space `[left, top, right, bottom]` caret rect (allowing zero-width
/// degenerate carets with positive height, which is standard for a blinking bar).
fn rect_from_uia_bounds(quad: [f64; 4]) -> Option<[i32; 4]> {
    if !quad.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [x, y, w, h] = quad;
    if w < 0.0 || h <= 0.0 {
        return None;
    }
    let left = x.round() as i32;
    let top = y.round() as i32;
    let right = (x + w.max(1.0)).round() as i32;
    let bottom = (y + h).round() as i32;
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

/// Best-effort caret/selection bounding rect via `IUIAutomationTextPattern` so
/// candidate windows follow the active text caret line inside multiline editors
/// even when no in-process TSF TIP is registered.
unsafe fn caret_rect_from_text_pattern(element: &IUIAutomationElement) -> Option<[i32; 4]> {
    // SAFETY: caller ensures COM MTA is initialized on this worker thread.
    let pattern = unsafe {
        element
            .GetCurrentPattern(UIA_TextPatternId)
            .ok()?
            .cast::<IUIAutomationTextPattern>()
            .ok()?
    };
    let selection = unsafe { pattern.GetSelection().ok()? };
    let count = unsafe { selection.Length().ok()? };
    if count <= 0 {
        return None;
    }
    let range = unsafe { selection.GetElement(0).ok()? };
    let sa = unsafe { range.GetBoundingRectangles().ok()? };
    if sa.is_null() {
        return None;
    }
    let mut rect = None;
    // SAFETY: `sa` is a non-null SAFEARRAY of `f64` quads returned by UIA; we
    // always balance SafeArrayAccessData/UnaccessData and destroy `sa`.
    unsafe {
        if let (Ok(lb), Ok(ub)) = (SafeArrayGetLBound(sa, 1), SafeArrayGetUBound(sa, 1))
            && ub - lb + 1 >= 4
        {
            let mut ptr = std::ptr::null_mut();
            if SafeArrayAccessData(sa, &mut ptr).is_ok() && !ptr.is_null() {
                let len = (ub - lb + 1) as usize;
                let values = std::slice::from_raw_parts(ptr.cast::<f64>(), len);
                // Use the last bounding quad (active caret end of selection).
                let start = (len / 4 - 1) * 4;
                rect = rect_from_uia_bounds([
                    values[start],
                    values[start + 1],
                    values[start + 2],
                    values[start + 3],
                ]);
                let _ = SafeArrayUnaccessData(sa);
            }
        }
        let _ = SafeArrayDestroy(sa);
    }
    rect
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

    #[test]
    fn uia_bounds_accepts_zero_width_caret_and_rejects_invalid_heights() {
        assert_eq!(
            rect_from_uia_bounds([320.4, 180.2, 0.0, 22.8]),
            Some([320, 180, 321, 203])
        );
        assert_eq!(
            rect_from_uia_bounds([320.0, 180.0, 14.0, 20.0]),
            Some([320, 180, 334, 200])
        );
        assert_eq!(rect_from_uia_bounds([320.0, 180.0, 10.0, 0.0]), None);
        assert_eq!(rect_from_uia_bounds([f64::NAN, 180.0, 10.0, 20.0]), None);
    }
}
