//! Out-of-process accessibility inspection (UI Automation + MSAA `OBJID_CARET`)
//! for editors whose caret or editability is not exposed via in-process TSF1
//! (for example WinUI 3 / XAML Islands `InputSiteWindowClass`, Qt/Skia custom
//! canvases, cross-process WebView2 children, and non-TSF controls).
//!
//! All COM/UIA/MSAA calls run exclusively on the host's out-of-process text
//! worker thread (MTA) with bounded 100 ms timeouts, never inside the target
//! application's UI thread.
use anyremote_text::Context;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Ole::{
                SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
                SafeArrayUnaccessData,
            },
            Variant::{VARIANT, VT_I4},
        },
        UI::{
            Accessibility::{
                CUIAutomation, CUIAutomation8, IAccessible, IUIAutomation, IUIAutomation2,
                IUIAutomationElement, IUIAutomationTextPattern, IUIAutomationTextPattern2,
                IUIAutomationTextRange, IUIAutomationValuePattern, ObjectFromLresult,
                UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID, UIA_CheckBoxControlTypeId,
                UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
                UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
                UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId,
                UIA_ScrollBarControlTypeId, UIA_SliderControlTypeId, UIA_TabItemControlTypeId,
                UIA_TextEditPatternId, UIA_TextPattern2Id, UIA_TextPatternId,
                UIA_ThumbControlTypeId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
            },
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClassNameW, GetWindowRect, GetWindowThreadProcessId,
                OBJID_CARET, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_GETOBJECT,
            },
        },
    },
    core::{BOOL, Interface},
};

const STATE_SYSTEM_INVISIBLE: u32 = 0x0000_8000;
const STATE_SYSTEM_OFFSCREEN: u32 = 0x0001_0000;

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
pub(crate) enum FocusEditability {
    Editable,
    /// Foreground window/pane/custom canvas with no UIA Edit/Document tree
    /// (for example Qt/Skia/Direct2D/Terminal surfaces) that is neither
    /// password-protected nor read-only and accepts committed Unicode.
    CustomCanvas,
    Sensitive,
    ReadOnly,
    NotEditable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusProbe {
    pub editability: FocusEditability,
    pub caret: Option<[i32; 4]>,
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
        // Prefer CUIAutomation8 (IUIAutomation2) so we can bound connection and
        // transaction timeouts to 100 ms and never stall on an unresponsive app.
        // SAFETY: standard in-proc out-of-process UIA COM proxy on our MTA worker.
        let automation = unsafe {
            CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .ok()
                .and_then(|uia2| {
                    let _ = uia2.SetConnectionTimeout(100);
                    let _ = uia2.SetTransactionTimeout(100);
                    uia2.cast::<IUIAutomation>().ok()
                })
                .or_else(|| {
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .ok()
                })
        };
        Self {
            automation,
            com_initialized,
        }
    }

    /// Unified out-of-process editability and caret probe.
    ///
    /// Caret precision hierarchy (only filling when no in-process caret exists):
    /// 1. `win32_caret` (`GetGUIThreadInfo::rcCaret`)
    /// 2. MSAA `OBJID_CARET` (`AccessibleObjectFromWindow` -> `accLocation`)
    /// 3. UIA `IUIAutomationTextPattern2::GetCaretRange` -> `GetBoundingRectangles`
    /// 4. UIA `IUIAutomationTextPattern::GetSelection` -> `GetBoundingRectangles`
    /// 5. Compact single-line `Edit`/`ComboBox` left-edge anchor (never a whole pane)
    pub(crate) fn probe_focused(
        &self,
        root_hwnd: HWND,
        target_pid: u32,
        focus_hwnd: Option<HWND>,
        win32_caret: Option<[i32; 4]>,
    ) -> FocusProbe {
        let accessible_caret = win32_caret.or_else(|| read_accessible_caret(root_hwnd, focus_hwnd));
        let Some(automation) = self.automation.as_ref() else {
            return FocusProbe {
                editability: FocusEditability::CustomCanvas,
                caret: accessible_caret,
            };
        };

        // SAFETY: Out-of-process UIA queries on the worker MTA thread.
        unsafe {
            let Ok(element) = automation.GetFocusedElement() else {
                return FocusProbe {
                    editability: FocusEditability::CustomCanvas,
                    caret: accessible_caret,
                };
            };
            let Ok(pid) = element.CurrentProcessId() else {
                return FocusProbe {
                    editability: FocusEditability::CustomCanvas,
                    caret: accessible_caret,
                };
            };
            let pid = pid as u32;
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
                return FocusProbe {
                    editability: FocusEditability::NotEditable,
                    caret: None,
                };
            }
            if element
                .CurrentIsEnabled()
                .is_ok_and(|enabled| !enabled.as_bool())
            {
                return FocusProbe {
                    editability: FocusEditability::ReadOnly,
                    caret: None,
                };
            }
            if element.CurrentIsPassword().is_ok_and(|pw| pw.as_bool()) {
                return FocusProbe {
                    editability: FocusEditability::Sensitive,
                    caret: None,
                };
            }

            let value_pattern = element
                .GetCurrentPattern(UIA_ValuePatternId)
                .ok()
                .and_then(|p| p.cast::<IUIAutomationValuePattern>().ok());
            if let Some(vp) = &value_pattern
                && vp.CurrentIsReadOnly().ok().is_some_and(|ro| ro.as_bool())
            {
                return FocusProbe {
                    editability: FocusEditability::ReadOnly,
                    caret: None,
                };
            }

            let has_text_edit = element.GetCurrentPattern(UIA_TextEditPatternId).is_ok();
            let Ok(control_type) = element.CurrentControlType() else {
                return FocusProbe {
                    editability: FocusEditability::CustomCanvas,
                    caret: accessible_caret,
                };
            };
            let text_caret = caret_rect_from_text_patterns(&element, root_hwnd);
            let is_editable = control_type == UIA_EditControlTypeId
                || (control_type == UIA_ComboBoxControlTypeId && value_pattern.is_some())
                || (control_type == UIA_DocumentControlTypeId
                    && (value_pattern.is_some()
                        || has_text_edit
                        || accessible_caret.is_some()
                        || focus_hwnd.is_some_and(is_input_site_hwnd)
                        || text_caret.is_some()))
                || has_text_edit;

            if is_editable {
                let caret = accessible_caret
                    .or(text_caret)
                    .or_else(|| compact_control_anchor(&element, control_type, root_hwnd));
                return FocusProbe {
                    editability: FocusEditability::Editable,
                    caret,
                };
            }

            if is_explicit_non_text_control(control_type) {
                return FocusProbe {
                    editability: FocusEditability::NotEditable,
                    caret: None,
                };
            }

            FocusProbe {
                editability: FocusEditability::CustomCanvas,
                caret: accessible_caret.or(text_caret),
            }
        }
    }

    /// Enrich an in-process TSF/IMM32 context snapshot with out-of-process
    /// accessibility caret and editability information.
    ///
    /// Never overwrites an already-valid, unclipped in-process caret.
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
        let existing_caret = context.caret.filter(|_| !context.clipped);
        if context.supported || context.can_insert {
            if existing_caret.is_none() {
                let probe = self.probe_focused(root_hwnd, target_pid, focus_hwnd, win32_caret);
                if probe.editability == FocusEditability::Sensitive {
                    context.sensitive = true;
                    context.supported = false;
                    context.can_insert = false;
                    context.caret = None;
                    context.clipped = true;
                    context.detail = "protected input".into();
                } else if let Some(rect) = probe.caret {
                    context.caret = Some(rect);
                    context.clipped = false;
                }
            }
            return;
        }

        let focus = focus_hwnd
            .filter(|h| !h.0.is_null())
            .or_else(|| (context.hwnd != 0).then_some(HWND(context.hwnd as usize as *mut _)));
        let probe = self.probe_focused(root_hwnd, target_pid, focus, win32_caret);
        match probe.editability {
            FocusEditability::Sensitive => {
                context.sensitive = true;
                context.can_insert = false;
                context.caret = None;
                context.clipped = true;
                context.detail = "protected input".into();
            }
            FocusEditability::ReadOnly => {
                context.read_only = true;
                context.can_insert = false;
                context.caret = None;
                context.clipped = true;
                context.detail = preserve_tsf_fallback_suffix("read-only control", &context.detail);
            }
            FocusEditability::Editable | FocusEditability::CustomCanvas => {
                if let Some(focus) = focus {
                    context.hwnd = focus.0 as u64;
                }
                context.can_insert = true;
                context.caret = existing_caret.or(probe.caret);
                context.clipped = context.caret.is_none();
                context.detail = preserve_tsf_fallback_suffix(
                    "Unicode input available; native composition unavailable",
                    &context.detail,
                );
            }
            FocusEditability::NotEditable => {
                if let Some(caret) = existing_caret.or(win32_caret) {
                    if let Some(focus) = focus {
                        context.hwnd = focus.0 as u64;
                    }
                    context.can_insert = true;
                    context.caret = Some(caret);
                    context.clipped = false;
                    context.detail = preserve_tsf_fallback_suffix(
                        "Unicode input available; native composition unavailable",
                        &context.detail,
                    );
                }
            }
        }
    }
}

fn preserve_tsf_fallback_suffix(base: &str, existing: &str) -> String {
    if let Some(idx) = existing.find("(TSF unavailable:") {
        format!("{base} {}", &existing[idx..])
    } else {
        base.into()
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

/// Query MSAA `OBJID_CARET` (`IAccessible::accLocation`), which exposes custom
/// carets (including Chromium, Qt, Scintilla, and Win32) in physical screen
/// pixels even when `GetGUIThreadInfo` reports no Win32 caret.
fn read_accessible_caret(root_hwnd: HWND, focus_hwnd: Option<HWND>) -> Option<[i32; 4]> {
    let mut root_rect = RECT::default();
    // SAFETY: read-only window bounds lookup for validation.
    if unsafe { GetWindowRect(root_hwnd, &mut root_rect) }.is_err() {
        return None;
    }
    let candidates = [focus_hwnd, Some(root_hwnd)];
    let mut seen = HWND::default();
    for hwnd in candidates.into_iter().flatten() {
        if hwnd.0.is_null() || hwnd == seen {
            continue;
        }
        seen = hwnd;
        // SAFETY: bounded 100 ms WM_GETOBJECT query avoids blocking the text
        // worker indefinitely (unlike AccessibleObjectFromWindow's unbounded
        // SendMessageW) when the target UI thread is inside a modal call such
        // as WebAuthn or a system dialog.
        let found = unsafe {
            let mut lresult = 0usize;
            let sent = SendMessageTimeoutW(
                hwnd,
                WM_GETOBJECT,
                WPARAM(0),
                LPARAM(OBJID_CARET.0 as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                Some(&mut lresult),
            );
            let mut raw = std::ptr::null_mut();
            if sent.0 == 0
                || lresult == 0
                || ObjectFromLresult(
                    LRESULT(lresult as isize),
                    &IAccessible::IID,
                    WPARAM(0),
                    &mut raw,
                )
                .is_err()
                || raw.is_null()
            {
                None
            } else {
                let object = IAccessible::from_raw(raw);
                let child = VARIANT::from(0i32);
                let visible = object.get_accState(&child).ok().is_some_and(|state| {
                    state.vt() == VT_I4
                        && (state.Anonymous.Anonymous.Anonymous.lVal as u32
                            & (STATE_SYSTEM_INVISIBLE | STATE_SYSTEM_OFFSCREEN))
                            == 0
                });
                if !visible {
                    None
                } else {
                    let (mut x, mut y, mut w, mut h) = (0, 0, 0, 0);
                    if object
                        .accLocation(&mut x, &mut y, &mut w, &mut h, &child)
                        .is_ok()
                        && w >= 0
                        && h > 0
                    {
                        validate_caret_in_root(
                            [x, y, x.saturating_add(w.max(2)), y.saturating_add(h)],
                            root_rect,
                        )
                    } else {
                        None
                    }
                }
            }
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

fn is_explicit_non_text_control(control_type: UIA_CONTROLTYPE_ID) -> bool {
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

fn validate_caret_in_root(rect: [i32; 4], root_rect: RECT) -> Option<[i32; 4]> {
    let [left, top, right, bottom] = rect;
    let right = right.max(left.saturating_add(1));
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    let root_w = root_rect.right.saturating_sub(root_rect.left);
    let root_h = root_rect.bottom.saturating_sub(root_rect.top);
    if height <= 0
        || root_w <= 0
        || root_h <= 0
        || left < root_rect.left.saturating_sub(4)
        || top < root_rect.top.saturating_sub(4)
        || right > root_rect.right.saturating_add(4)
        || bottom > root_rect.bottom.saturating_add(4)
    {
        return None;
    }
    // Never treat an entire window or full-size pane as an insertion caret.
    if width >= root_w.saturating_sub(16) && height >= root_h.saturating_sub(16) {
        return None;
    }
    Some([left, top, right, bottom])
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
    let right = (x + w.max(2.0)).round() as i32;
    let bottom = (y + h).round() as i32;
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

unsafe fn bounding_rect_from_range(
    range: &IUIAutomationTextRange,
    root_rect: RECT,
) -> Option<[i32; 4]> {
    // SAFETY: caller ensures COM MTA is initialized on this worker thread.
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
                ])
                .and_then(|r| validate_caret_in_root(r, root_rect));
                let _ = SafeArrayUnaccessData(sa);
            }
        }
        let _ = SafeArrayDestroy(sa);
    }
    rect
}

/// Best-effort caret bounding rect via `IUIAutomationTextPattern2::GetCaretRange`
/// (exact caret in WinUI 3 / XAML Islands / Word / Chromium) followed by
/// `IUIAutomationTextPattern::GetSelection`.
unsafe fn caret_rect_from_text_patterns(
    element: &IUIAutomationElement,
    root_hwnd: HWND,
) -> Option<[i32; 4]> {
    // SAFETY: caller ensures COM MTA is initialized on this worker thread and
    // `element` / `root_hwnd` are live for these read-only UIA queries.
    unsafe {
        let mut root_rect = RECT::default();
        if GetWindowRect(root_hwnd, &mut root_rect).is_err() {
            return None;
        }
        // 1. Prefer TextPattern2::GetCaretRange (reports exact caret even for collapsed ranges).
        if let Ok(pattern2) = element
            .GetCurrentPattern(UIA_TextPattern2Id)
            .and_then(|p| p.cast::<IUIAutomationTextPattern2>())
        {
            let mut active = BOOL(0);
            if let Ok(range) = pattern2.GetCaretRange(&mut active)
                && active.as_bool()
                && let Some(rect) = bounding_rect_from_range(&range, root_rect)
            {
                return Some(rect);
            }
        }
        // 2. Fallback to TextPattern::GetSelection.
        let pattern = element
            .GetCurrentPattern(UIA_TextPatternId)
            .ok()?
            .cast::<IUIAutomationTextPattern>()
            .ok()?;
        let selection = pattern.GetSelection().ok()?;
        let count = selection.Length().ok()?;
        if count <= 0 {
            return None;
        }
        let range = selection.GetElement(0).ok()?;
        bounding_rect_from_range(&range, root_rect)
    }
}

/// Anchor to the left edge of a compact single-line `Edit`/`ComboBox` control
/// (for example an empty WinUI 3 address bar or search box before the first
/// glyph is typed). Never anchors to full-height multiline documents or panes.
unsafe fn compact_control_anchor(
    element: &IUIAutomationElement,
    control_type: UIA_CONTROLTYPE_ID,
    root_hwnd: HWND,
) -> Option<[i32; 4]> {
    if control_type != UIA_EditControlTypeId && control_type != UIA_ComboBoxControlTypeId {
        return None;
    }
    // SAFETY: caller ensures COM MTA is initialized and handles are live for read-only queries.
    unsafe {
        let mut root_rect = RECT::default();
        if GetWindowRect(root_hwnd, &mut root_rect).is_err() {
            return None;
        }
        let rect = element.CurrentBoundingRectangle().ok()?;
        let dpi = GetDpiForWindow(root_hwnd).max(96) as i32;
        let max_single_line_h = ((dpi * 80) / 96).max(80);
        let height = rect.bottom.saturating_sub(rect.top);
        if rect.right <= rect.left || height <= 0 || height > max_single_line_h {
            return None;
        }
        let inset = ((dpi * 6) / 96).max(4).min((rect.right - rect.left) / 4);
        let x = rect.left.saturating_add(inset);
        validate_caret_in_root([x, rect.top, x.saturating_add(2), rect.bottom], root_rect)
    }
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
    fn validate_caret_rejects_empty_outside_and_full_window_rects() {
        let root = RECT {
            left: 100,
            top: 100,
            right: 900,
            bottom: 700,
        };
        assert_eq!(
            validate_caret_in_root([150, 200, 150, 224], root),
            Some([150, 200, 151, 224])
        );
        assert_eq!(validate_caret_in_root([100, 100, 900, 700], root), None);
        assert_eq!(validate_caret_in_root([150, 220, 152, 220], root), None);
        assert_eq!(validate_caret_in_root([50, 200, 52, 220], root), None);
    }

    #[test]
    fn rect_from_uia_bounds_accepts_zero_width_caret_and_rejects_invalid() {
        assert_eq!(
            rect_from_uia_bounds([120.4, 340.6, 0.0, 22.0]),
            Some([120, 341, 122, 363])
        );
        assert_eq!(
            rect_from_uia_bounds([100.0, 200.0, 12.0, 24.0]),
            Some([100, 200, 112, 224])
        );
        assert_eq!(rect_from_uia_bounds([100.0, 200.0, 10.0, 0.0]), None);
        assert_eq!(rect_from_uia_bounds([100.0, 200.0, -1.0, 20.0]), None);
        assert_eq!(rect_from_uia_bounds([f64::NAN, 200.0, 2.0, 20.0]), None);
    }

    #[test]
    fn preserve_tsf_fallback_suffix_retains_root_cause_diagnostic() {
        assert_eq!(
            preserve_tsf_fallback_suffix(
                "Unicode input available; native composition unavailable",
                "in-process IMM32/caret observation active (TSF unavailable: ActivateProfile S_FALSE)",
            ),
            "Unicode input available; native composition unavailable (TSF unavailable: ActivateProfile S_FALSE)"
        );
        assert_eq!(
            preserve_tsf_fallback_suffix(
                "Unicode input available; native composition unavailable",
                "no editable native text context",
            ),
            "Unicode input available; native composition unavailable"
        );
    }
}
