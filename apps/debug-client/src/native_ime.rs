//! Local IMM adapter. All calls and caches belong exclusively to the mapped
//! surface's GUI thread. A window procedure never waits for the remote editor.
use crate::{
    ime::{Edit, Editor, ImePlacement},
    viewer::{self, Event},
};
mod input_scopes;
#[cfg(test)]
mod tests;
use anyremote_text::{Context, MAX_TEXT, Preedit, Surrounding};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
};
#[cfg(test)]
pub(crate) use tests::check_mapped_keyboard_fallback;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{CLEARTYPE_QUALITY, ClientToScreen, DEFAULT_CHARSET, FW_NORMAL, LOGFONTW},
    UI::{
        HiDpi::GetDpiForWindow,
        Input::{
            Ime::*,
            KeyboardAndMouse::{
                GetFocus, GetKeyState, GetKeyboardLayout, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW,
                VK_CONTROL, VK_MENU, VK_PROCESSKEY, VK_SHIFT,
            },
        },
        WindowsAndMessaging::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOwner {
    /// Key belongs strictly to the local IME (live composition or IME protocol key).
    Local,
    /// Key belongs to the remote host. Stores the resolved virtual key so repeats
    /// and key-ups arriving as `VK_PROCESSKEY` still resolve to the same VK and
    /// never leak `0xE5` into `RawKey`.
    Remote(u16),
    /// Modifier or lock key that arrived as `VK_PROCESSKEY` outside composition:
    /// run `TranslateMessage` locally so solo-modifier IME mode toggles (such as
    /// Shift CN/EN) keep working, while still forwarding the resolved VK remotely
    /// so chords like `Shift+Enter`, `Shift+Arrows`, and `Ctrl+A` keep their
    /// remote modifier state.
    Both(u16),
}

impl KeyOwner {
    fn is_local_only(self) -> bool {
        matches!(self, Self::Local)
    }

    fn needs_translate(self) -> bool {
        matches!(self, Self::Local | Self::Both(_))
    }

    fn remote_vk(self) -> Option<u16> {
        match self {
            Self::Local => None,
            Self::Remote(vk) | Self::Both(vk) => Some(vk),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonComposingRoute {
    /// Strictly local IME protocol/mode key (`VK_KANA`, `VK_CONVERT`, etc.).
    LocalIme,
    /// Non-character editing/navigation/function key or `Ctrl`/`Alt` shortcut
    /// that cannot start an IME composition outside an active preedit; bypass
    /// `TranslateMessage` completely and forward the resolved VK remotely.
    DirectRemote(u16),
    /// Modifier/lock key wrapped as `VK_PROCESSKEY`: let local IME observe the
    /// key via `TranslateMessage` AND forward the resolved VK remotely.
    TranslateAndRemote(u16),
    /// Printable key or explicit IME toggle chord (`Ctrl+Space`, `Ctrl+.`,
    /// `Shift+Space`) wrapped as `VK_PROCESSKEY`: run `TranslateMessage` and
    /// forward remotely if the IME produced no composition/character output.
    ProbeIme { vk: u16, mode_toggle_chord: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyProbe {
    /// Outside composition: key wrapped as `VK_PROCESSKEY` whose resolved VK
    /// should forward remotely if `TranslateMessage` emits no IME output.
    OutsideComposition { vk: u16, mode_toggle_chord: bool },
    /// Inside composition: `Local.composing` is set, so `TranslateMessage`
    /// runs first, but if the IME produces zero synchronous/queued messages
    /// AND the IMC composition string is empty (`GCS_COMPSTR <= 0`), the
    /// stale `composing` flag self-heals and the key forwards remotely.
    ActiveComposition { vk: u16, modifier: bool },
}

#[derive(Default)]
struct Local {
    editor: Option<Editor>,
    composing: bool,
    /// Set when `WM_IME_COMPOSITION` explicitly empties or commits preedit
    /// before `WM_IME_ENDCOMPOSITION` arrives, preventing stale `composing`
    /// from swallowing subsequent control keys such as Backspace or Enter.
    preedit_empty: bool,
    /// Monotonic counter bumped only on genuine synchronous IME output
    /// (composition start/non-empty update/result, candidate open/change,
    /// printable character, or dead character).
    ime_output_seq: u64,
    /// Monotonic counter bumped on IME open/conversion/sentence mode changes,
    /// consulted only for explicit IME mode-toggle chords (`Ctrl+Space`,
    /// `Ctrl+.`, `Shift+Space`).
    ime_mode_seq: u64,
    placement: Option<ImePlacement>,
    /// Most recent valid placement observed on this viewer HWND, retained across
    /// brief `keep_ime_attached` text-lease reloads so Windows 11 CUAS/IMM
    /// never falls back to `(0, 0)` top-left if the user types right on focus.
    last_placement: Option<ImePlacement>,
    /// Last `Ime::context_seq()` observed by `update_document`.
    last_context_seq: u64,
    /// When a left-button click arrives outside composition, remembers the
    /// `last_context_seq` at click time so pre-click remote placements re-sent
    /// on subsequent ticks stay suppressed until a post-click `TextContext`
    /// arrives from the host.
    suppressed_before_seq: Option<u64>,
    /// True while `sync_with_policy` kept the HIMC attached across a transient
    /// text-lease open/retry without an active `editor` yet.
    pending_lease: bool,
    /// Last `ISC_SHOWUICOMPOSITIONWINDOW` suppression state applied in
    /// `WM_IME_SETCONTEXT` (`Some(true)` = default GDI composition window
    /// suppressed for native inline remote preedit; `Some(false)` = local
    /// fallback preedit UI allowed; `None` = deactivated/uninitialized).
    applied_native_ui: Option<bool>,
    cursor: u32,
    feed: Option<Surrounding>,
    context_revision: Option<u64>,
    scopes: Vec<i32>,
    // WM_IME_CHAR may repeat an already consumed GCS_RESULTSTR.
    echo: VecDeque<u16>,
    char_echo: VecDeque<u16>,
    local_key: bool,
    surrogate: Option<u16>,
    // Record the owner of each physical down. Its up cannot change sides if
    // TranslateMessage opened/closed the IME or changed VK_PROCESSKEY to a VK.
    held: std::collections::HashMap<u32, KeyOwner>,
}

#[derive(Default)]
pub(crate) struct SurfaceState {
    local: RefCell<Local>,
    dispatch: Cell<Option<(u32, usize, isize, bool)>>,
    suspended_context: Cell<Option<HIMC>>,
}

fn read_local<T>(f: impl FnOnce(&Local) -> T) -> T {
    f(&viewer::surface_context().ime.local.borrow())
}
fn write_local<T>(f: impl FnOnce(&mut Local) -> T) -> T {
    f(&mut viewer::surface_context().ime.local.borrow_mut())
}

/// Unbind local IMM while this surface has no verified editor.
fn physical_only(hwnd: HWND, physical: bool) {
    if physical
        == viewer::surface_context()
            .ime
            .suspended_context
            .get()
            .is_some()
    {
        return;
    }
    if physical {
        write_local(|s| {
            s.last_placement = None;
            s.suppressed_before_seq = None;
            s.pending_lease = false;
            s.applied_native_ui = None;
        });
        update_document(hwnd, None, None, None, false, 0);
        // SAFETY: the viewer owns this HWND on the current GUI thread. Save
        // its exact prior association; the borrowed HIMC is never destroyed.
        let previous = unsafe { ImmAssociateContext(hwnd, HIMC::default()) };
        viewer::surface_context()
            .ime
            .suspended_context
            .set(Some(previous));
    } else if let Some(previous) = viewer::surface_context().ime.suspended_context.take() {
        // SAFETY: restore the original association to the same live surface.
        unsafe { ImmAssociateContext(hwnd, previous) };
    }
}

struct InputContext(HWND, HIMC);
impl InputContext {
    fn get(hwnd: HWND) -> Option<Self> {
        // SAFETY: all calls originate on the owner thread of the native surface.
        let himc = unsafe { ImmGetContext(hwnd) };
        (!himc.0.is_null()).then(|| Self(hwnd, himc))
    }
}
impl Drop for InputContext {
    fn drop(&mut self) {
        // SAFETY: this object balances exactly one successful ImmGetContext.
        unsafe {
            let _ = ImmReleaseContext(self.0, self.1);
        }
    }
}

fn bytes(
    context: HIMC,
    kind: IME_COMPOSITION_STRING,
    limit: usize,
    optional: bool,
) -> Option<Vec<u8>> {
    // SAFETY: the first call asks for a byte length; the second writes only
    // into the bounded initialized slice. A changed length rejects the read.
    unsafe {
        let len = ImmGetCompositionStringW(context, kind, None, 0);
        if optional && len == -1 {
            return Some(Vec::new());
        }
        let len = usize::try_from(len).ok().filter(|n| *n <= limit)?;
        let mut data = vec![0; len];
        if len > 0
            && ImmGetCompositionStringW(context, kind, Some(data.as_mut_ptr().cast()), len as u32)
                != len as i32
        {
            return None;
        }
        Some(data)
    }
}

fn units(context: HIMC, kind: IME_COMPOSITION_STRING) -> Option<Vec<u16>> {
    let data = bytes(context, kind, MAX_TEXT * 2, false)?;
    let (pairs, rest) = data.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let units = pairs
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect::<Vec<_>>();
    anyremote_text::validate_text(&units).ok()?;
    Some(units)
}

fn preedit(context: HIMC) -> Option<Preedit> {
    let text = units(context, GCS_COMPSTR)?;
    let mut attributes = bytes(context, GCS_COMPATTR, MAX_TEXT, true)?;
    if attributes.is_empty() {
        attributes.resize(text.len(), 0);
    }
    // SAFETY: GCS_CURSORPOS returns a UTF-16 offset, not bytes in a buffer.
    let cursor = unsafe { ImmGetCompositionStringW(context, GCS_CURSORPOS, None, 0) };
    let cursor = if cursor == -1 {
        text.len() as u32
    } else {
        u32::try_from(cursor).ok()?
    };
    let edit = Preedit {
        text,
        attributes,
        cursor,
    };
    edit.validate().ok()?;
    Some(edit)
}

fn default_line_height(dpi: u32) -> i32 {
    let dpi = dpi.max(96) as i32;
    ((dpi * 20) / 96).max(16)
}

fn normalize_caret_rect_for_dpi(dpi: u32, [left, top, right, bottom]: [i32; 4]) -> [i32; 4] {
    let right = if right.saturating_sub(left) < 2 {
        left.saturating_add(2)
    } else {
        right
    };
    let bottom = if bottom.saturating_sub(top) < 6 {
        top.saturating_add(default_line_height(dpi))
    } else {
        bottom
    };
    [left, top, right, bottom]
}

fn effective_placement(hwnd: HWND, s: &Local) -> Option<ImePlacement> {
    if let Some(placement) = s.placement.or(s.last_placement) {
        return Some(placement);
    }
    if s.editor.is_none() && !s.pending_lease {
        return None;
    }
    let [x, y] = viewer::surface_context().last_click.get()?;
    // SAFETY: read-only DPI and client bounds queries on the viewer HWND.
    let (line_h, doc) = unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let line_h = default_line_height(dpi);
        let mut client = RECT::default();
        let doc = if GetClientRect(hwnd, &mut client).is_ok() {
            [client.left, client.top, client.right, client.bottom]
        } else {
            [0, 0, x.saturating_add(2), y.saturating_add(line_h)]
        };
        (line_h, doc)
    };
    Some(ImePlacement {
        caret: [x, y, x.saturating_add(2), y.saturating_add(line_h)],
        document: doc,
    })
}

fn composition_font_height(dpi: u32, caret: Option<[i32; 4]>) -> i32 {
    let default_h = default_line_height(dpi);
    let dpi = dpi.max(96) as i32;
    let min_h = ((dpi * 14) / 96).max(12);
    let max_h = ((dpi * 48) / 96).max(36);
    caret
        .map(|[_, top, _, bottom]| bottom.saturating_sub(top))
        .filter(|&h| h > 0)
        .map_or(default_h, |h| h.clamp(min_h, max_h))
}

fn set_composition_font(hwnd: HWND, himc: HIMC, caret: Option<[i32; 4]>) {
    // SAFETY: read-only DPI query on our viewer HWND.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let height = composition_font_height(dpi, caret);
    let mut font = LOGFONTW {
        // Positive lfHeight matches total cell height (tmHeight) to the caret
        // height; negative lfHeight specifies em-height excluding internal
        // leading, which oversizes the local composition box by ~33%.
        lfHeight: height,
        lfWeight: FW_NORMAL.0 as i32,
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    for (slot, unit) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
        *slot = unit;
    }
    // SAFETY: `font` is an initialized Win32 LOGFONTW on the owning GUI thread.
    unsafe {
        let _ = ImmSetCompositionFontW(himc, &font);
    }
}

fn set_position(hwnd: HWND, caret: Option<[i32; 4]>, indices: u32, set_font: bool) {
    let Some(context) = InputContext::get(hwnd) else {
        return;
    };
    // SAFETY: read-only DPI query on our viewer HWND.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let caret = caret.map(|rect| normalize_caret_rect_for_dpi(dpi, rect));
    if set_font {
        set_composition_font(hwnd, context.1, caret);
    }
    let mut composition = COMPOSITIONFORM::default();
    let mut candidate = CANDIDATEFORM::default();
    if let Some([left, top, right, bottom]) = caret {
        // CFS_FORCE_POSITION pins Windows' default fallback composition box
        // directly at (left, top) instead of letting the IME shift it below
        // candidate.rcArea (unlike CFS_POINT, which permits IME adjustment).
        composition.dwStyle = CFS_FORCE_POSITION;
        composition.ptCurrentPos = POINT { x: left, y: top };
        candidate.dwStyle = CFS_EXCLUDE;
        candidate.ptCurrentPos = POINT { x: left, y: top };
        candidate.rcArea = RECT {
            left,
            top,
            right,
            bottom,
        };
    }
    // SAFETY: forms contain only client-relative coordinates. Clear to CFS_DEFAULT
    // when the remote observation no longer matches a presented surface.
    unsafe {
        let _ = ImmSetCompositionWindow(context.1, &composition);
        for i in 0..4 {
            if indices & (1 << i) != 0 {
                candidate.dwIndex = i;
                let _ = ImmSetCandidateWindow(context.1, &candidate);
            }
        }
    }
}

fn cancel(hwnd: HWND) {
    if let Some(input) = InputContext::get(hwnd) {
        // SAFETY: this is our surface's active local composition. No RefCell
        // borrows remain across IMM, which can reenter the window procedure.
        unsafe {
            let _ = ImmNotifyIME(input.1, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
        }
    }
}

/// A moved top-level HWND can keep exactly the same client-relative caret.
/// Reapply it so the input method updates an already visible candidate popup.
pub(crate) fn reposition(hwnd: HWND) {
    let _scope = viewer::enter_window(hwnd);
    let caret = read_local(|s| effective_placement(hwnd, s).map(|p| p.caret));
    if let Some(caret) = caret {
        set_position(hwnd, Some(caret), 0xf, true);
    }
}

pub(crate) fn on_pointer_click(hwnd: HWND) {
    let _scope = viewer::enter_window(hwnd);
    let caret = write_local(|s| {
        if !s.composing {
            // A fresh left-click invalidates cached pre-click placements until
            // the host's post-click `TextContext` arrives (triggered on click
            // release), so typing during the click RTT anchors at the clicked
            // field instead of a stale input box from earlier.
            s.last_placement = None;
            if s.placement.is_some() {
                s.suppressed_before_seq = Some(s.last_context_seq);
                s.placement = None;
            }
        }
        effective_placement(hwnd, s).map(|p| p.caret)
    });
    if let Some(caret) = caret {
        set_position(hwnd, Some(caret), 0xf, true);
    }
}

/// Clears click-anchored suppression when a press turns out to be a native
/// window-frame gesture (titlebar drag / border resize / caption double-click)
/// rather than a document click.
pub(crate) fn cancel_pointer_click(hwnd: HWND) {
    let _scope = viewer::enter_window(hwnd);
    viewer::surface_context().last_click.set(None);
    write_local(|s| {
        s.suppressed_before_seq = None;
    });
}

pub(crate) fn sync(
    hwnd: HWND,
    editor: Option<Editor>,
    context: Option<&Context>,
    placement: Option<ImePlacement>,
) {
    sync_with_policy(hwnd, editor, context, placement, false, 0);
}

fn should_suppress_ime_composition_window(editor: Option<Editor>, pending_lease: bool) -> bool {
    editor.map_or(pending_lease, |e| e.native_composition)
}

pub(crate) fn sync_with_policy(
    hwnd: HWND,
    editor: Option<Editor>,
    context: Option<&Context>,
    placement: Option<ImePlacement>,
    keep_ime_attached: bool,
    context_seq: u64,
) {
    let _scope = viewer::enter_window(hwnd);
    // Native focus notifications can be in flight while the protocol queue
    // drains. Never repopulate an unfocused window's local document cache.
    // SAFETY: this queries the focus of the surface's owning thread.
    let focused = unsafe { GetFocus() } == hwnd;
    let editor = editor.filter(|_| focused);
    if editor.is_none() {
        if focused && keep_ime_attached {
            // Transient text-lease open/retry (e.g. host Busy during a Toast
            // notification or catalog WinEvent): clear local editor metadata
            // without detaching the HWND's HIMC or resetting IMM placement to
            // `(0, 0)` top-left so Windows 11 does not flash the IME to English
            // or jump the candidate window while the lease is opening.
            write_local(|s| {
                s.pending_lease = true;
                if let Some(p) = s.placement {
                    s.last_placement = Some(p);
                }
            });
            update_document(hwnd, None, None, None, false, context_seq);
            return;
        }
        physical_only(hwnd, true);
        return;
    }
    write_local(|s| s.pending_lease = false);
    let was_suspended = viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some();
    // Populate `state.editor` (and known placement) before restoring the HIMC
    // so the synchronous WM_IME_SETCONTEXT from ImmAssociateContext observes
    // `native_composition` and positions HIMC at the live caret immediately.
    if was_suspended {
        write_local(|s| {
            s.editor = editor;
            if s.suppressed_before_seq.is_none() {
                s.placement = placement;
            }
        });
        physical_only(hwnd, false);
    }
    update_document(hwnd, editor, context, placement, was_suspended, context_seq);
    let desired_native_ui = editor.map(|e| e.native_composition);
    if !was_suspended && read_local(|s| s.applied_native_ui) != desired_native_ui {
        // SAFETY: Re-notify Windows' default IME UI window when switching
        // between inline remote preedit and local fallback composition, or
        // when `WM_IME_SETCONTEXT` ran while the lease was still opening.
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_IME_SETCONTEXT,
                Some(WPARAM(1)),
                Some(LPARAM(ISC_SHOWUIALL as isize)),
            );
        }
    }
}

fn resolve_document_placement(
    changed: bool,
    composing: bool,
    preedit_empty: bool,
    current: Option<ImePlacement>,
    incoming: Option<ImePlacement>,
) -> Option<ImePlacement> {
    // Keep the candidate window anchored at composition start while a non-empty
    // preedit is live on the same editor. Remote TSF updates advance the caret
    // along the preedit (and some Qt/CUAS editors return degenerate 1px rects
    // mid-composition), which would otherwise make the candidate popup jump
    // between keystrokes. Unlock immediately once preedit empties/ends so the
    // post-commit caret applies for the next composition.
    if !changed && composing && ((!preedit_empty && current.is_some()) || incoming.is_none()) {
        current
    } else {
        incoming
    }
}

fn update_document(
    hwnd: HWND,
    editor: Option<Editor>,
    context: Option<&Context>,
    placement: Option<ImePlacement>,
    force_changed: bool,
    context_seq: u64,
) {
    let (cancel_old, place, scopes) = write_local(|state| {
        let old = state.editor;
        let changed = force_changed || old != editor;
        let cancel_old = changed && state.composing;
        if changed {
            state.composing = false;
            state.preedit_empty = false;
            state.echo.clear();
            state.char_echo.clear();
            state.local_key = false;
            state.surrogate = None;
            state.cursor = 0;
            state.suppressed_before_seq = None;
        } else if let Some(seq) = state.suppressed_before_seq
            && context_seq != seq
        {
            state.suppressed_before_seq = None;
        }
        state.last_context_seq = context_seq;
        state.editor = editor;
        let incoming = if state.suppressed_before_seq.is_some() {
            None
        } else {
            placement
        };
        let resolved_placement = resolve_document_placement(
            changed,
            state.composing,
            state.preedit_empty,
            state.placement,
            incoming,
        );
        let place = state.placement != resolved_placement || changed;
        state.placement = resolved_placement;
        if let Some(p) = resolved_placement {
            state.last_placement = Some(p);
        }
        let revision = context.map(|c| c.revision);
        let mut scope_update = None;
        if changed || state.context_revision != revision {
            state.context_revision = revision;
            state.feed = context.and_then(|c| c.surrounding.clone());
            let scopes = input_scopes::hints(context);
            if state.scopes != scopes {
                state.scopes.clone_from(&scopes);
                scope_update = Some(scopes);
            }
        }
        (cancel_old, place, scope_update)
    });
    if cancel_old {
        // Hide the new editor from cancellation messages belonging to the old one.
        write_local(|s| s.editor = None);
        cancel(hwnd);
        write_local(|s| s.editor = editor);
    }
    if place {
        let (caret, pending_lease) = read_local(|s| {
            (
                effective_placement(hwnd, s).map(|p| p.caret),
                s.pending_lease,
            )
        });
        // During a transient `keep_ime_attached` lease reload, never clear IMM
        // back to `CFS_DEFAULT` (`(0, 0)` top-left) when no caret is available
        // yet; reapply the preserved/clicked caret when known.
        if caret.is_some() || !pending_lease {
            set_position(hwnd, caret, 0xf, caret.is_some());
        }
    }
    if let Some(scopes) = scopes {
        input_scopes::apply(hwnd, &scopes);
    }
}

fn is_key(message: u32) -> bool {
    matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
}
fn key_tag(vk: u16, flags: isize) -> u32 {
    let mut scan = (flags as u32 >> 16) & 0x1ff;
    // Right Shift (0x36) is non-E0 in Set-1 even when HID/RDP sets bit 24.
    if (scan & 0xff) == 0x36 {
        scan = 0x36;
    }
    if scan == 0 {
        0x10000 | u32::from(vk)
    } else {
        scan
    }
}

fn is_local_hardware_media_vk(vk: u16) -> bool {
    // Hardware volume (VK_VOLUME_MUTE/DOWN/UP) and media transport
    // (VK_MEDIA_NEXT/PREV/STOP/PLAY_PAUSE) always belong to the client OS;
    // bypass IME completely even during an active composition so they reach
    // DefWindowProcW directly without disturbing composition state.
    matches!(vk, 0xad..=0xb3)
}

fn is_ime_protocol_vk(vk: u16) -> bool {
    matches!(vk, 0x15..=0x1a | 0x1c..=0x1f | 0xe5 | 0xe7 | 0xf0..=0xf5)
}

fn is_modifier_or_lock_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x10..=0x12 | 0x14 | 0x5b..=0x5c | 0x90..=0x91 | 0xa0..=0xa5
    )
}

/// Hardware Set-1 scan codes whose VK is independent of the active keyboard
/// layout. For these keys, the scan code in `lParam` is strictly more reliable
/// than `ImmGetVirtualKey`, which Windows 11 CUAS/TSF IMEs (such as WeType and
/// Microsoft Pinyin) frequently leave as `0`, `0xE5`, or a stale prior key.
fn is_layout_invariant_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x08 // VK_BACK
            | 0x09 // VK_TAB
            | 0x0c // VK_CLEAR
            | 0x0d // VK_RETURN
            | 0x10..=0x14 // Shift, Ctrl, Alt, Pause, CapsLock
            | 0x1b // VK_ESCAPE
            | 0x20 // VK_SPACE
            | 0x21..=0x28 // PgUp..Down
            | 0x2c..=0x2e // PrintScreen, Insert, Delete
            | 0x5b..=0x5d // LWin, RWin, Apps
            | 0x70..=0x87 // F1..F24
            | 0x90..=0x91 // NumLock, ScrollLock
            | 0xa0..=0xb7 // L/R modifiers, browser/media/launch keys
    )
}

fn is_strictly_non_ime_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x08 // VK_BACK
            | 0x09 // VK_TAB
            | 0x0c // VK_CLEAR
            | 0x0d // VK_RETURN
            | 0x13 // VK_PAUSE
            | 0x1b // VK_ESCAPE
            | 0x21..=0x28 // PgUp, PgDn, End, Home, Left, Up, Right, Down
            | 0x2c..=0x2e // PrintScreen, Insert, Delete
            | 0x5d // VK_APPS
            | 0x70..=0x87 // F1..F24
            | 0xa6..=0xb7 // Browser, volume, media, launch keys
    )
}

fn map_scan_code_to_vk(flags: isize) -> Option<u16> {
    let scan = ((flags as usize) >> 16) & 0xff;
    if scan == 0 {
        return None;
    }
    // Windows MAPVK_VSC_TO_VK_EX maps 0x36 (Right Shift) and 0x45 (NumLock)
    // without the 0xE0 prefix, even when WM_KEYDOWN sets KF_EXTENDED.
    let extended = ((flags as usize) & (1 << 24)) != 0 && !matches!(scan, 0x36 | 0x45);
    let vsc = (scan as u32) | if extended { 0xe000 } else { 0 };
    // SAFETY: read-only layout lookup on the current GUI thread.
    let vk = unsafe { MapVirtualKeyExW(vsc, MAPVK_VSC_TO_VK_EX, Some(GetKeyboardLayout(0))) };
    u16::try_from(vk)
        .ok()
        .filter(|&code| code != 0 && code <= 0xfe && code != VK_PROCESSKEY.0)
}

fn resolve_vk_from_parts(raw_vk: u16, scan_vk: Option<u16>, imm_vk: u16) -> Option<u16> {
    if raw_vk != VK_PROCESSKEY.0 {
        return (raw_vk != 0 && raw_vk <= 0xfe).then_some(raw_vk);
    }
    if let Some(vk) = scan_vk
        && is_layout_invariant_vk(vk)
    {
        return Some(vk);
    }
    let valid_imm = (imm_vk != 0 && imm_vk <= 0xfe && imm_vk != VK_PROCESSKEY.0).then_some(imm_vk);
    // Reject a stale layout-invariant ImmGetVirtualKey when the hardware scan
    // code belongs to a different printable/layout key (for example Backspace
    // cached in IMC.vKey right before a letter key).
    match (scan_vk, valid_imm) {
        (Some(_scan), Some(imm)) if !is_layout_invariant_vk(imm) => Some(imm),
        (Some(scan), _) => Some(scan),
        (None, Some(imm)) => Some(imm),
        (None, None) => None,
    }
}

/// Resolve the real virtual key behind a Win32 key message, handling Windows 11
/// TSF/CUAS IMEs where `wParam == VK_PROCESSKEY` and `ImmGetVirtualKey` may
/// return `0`, `0xE5`, or a stale key from the previous message.
fn resolve_real_vk(hwnd: HWND, raw_vk: u16, flags: isize) -> Option<u16> {
    if raw_vk != VK_PROCESSKEY.0 {
        return resolve_vk_from_parts(raw_vk, None, 0);
    }
    let scan_vk = map_scan_code_to_vk(flags);
    if let Some(vk) = scan_vk
        && is_layout_invariant_vk(vk)
    {
        return Some(vk);
    }
    // SAFETY: read-only IMM query on this thread's surface HWND.
    let imm_vk = unsafe { ImmGetVirtualKey(hwnd) } as u16;
    resolve_vk_from_parts(raw_vk, scan_vk, imm_vk)
}

fn modifier_state() -> (bool, bool, bool) {
    // SAFETY: read-only synchronous modifier queries on the current GUI thread.
    unsafe {
        let ctrl = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
        let alt = GetKeyState(i32::from(VK_MENU.0)) < 0;
        let shift = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
        (ctrl, alt, shift)
    }
}

/// Pure routing table for keys arriving when NO local composition is active.
fn classify_key_outside_composition(
    raw_vk: u16,
    resolved_vk: Option<u16>,
    sys_key: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
) -> NonComposingRoute {
    let Some(vk) = resolved_vk else {
        return NonComposingRoute::LocalIme;
    };
    if is_ime_protocol_vk(vk) {
        return NonComposingRoute::LocalIme;
    }
    let wrapped = raw_vk == VK_PROCESSKEY.0;
    if is_modifier_or_lock_vk(vk) {
        // Always pass modifier/lock keys through TranslateMessage while local
        // IME is attached, even when not wrapped as VK_PROCESSKEY (for example
        // Microsoft Pinyin / WeType in English mode delivers raw VK_SHIFT).
        // TranslateMessage never emits WM_CHAR for bare modifiers, and both CN
        // and EN modes need Shift to reach the local IME to toggle cleanly.
        return NonComposingRoute::TranslateAndRemote(vk);
    }
    if !wrapped {
        return NonComposingRoute::DirectRemote(vk);
    }
    if is_strictly_non_ime_vk(vk) {
        return NonComposingRoute::DirectRemote(vk);
    }
    // Alt-only shortcuts (`Alt+<key>` without Ctrl, preserving international
    // AltGr = Ctrl+Alt) never start a local IME composition.
    let alt_only = (sys_key || alt) && !ctrl;
    if alt_only {
        return NonComposingRoute::DirectRemote(vk);
    }
    // Ctrl-only shortcuts (`Ctrl+A`, `Ctrl+C/V/X/Z`, `Ctrl+0..9`, etc.) never
    // start composition, except standard CJK IME toggles `Ctrl+Space` and
    // `Ctrl+.` (CN/EN punctuation toggle), which stay on the probe path.
    let ctrl_only = ctrl && !alt;
    if ctrl_only {
        return if matches!(vk, 0x20 | 0xbe) {
            NonComposingRoute::ProbeIme {
                vk,
                mode_toggle_chord: true,
            }
        } else {
            NonComposingRoute::DirectRemote(vk)
        };
    }
    let mode_toggle_chord = shift && vk == 0x20;
    NonComposingRoute::ProbeIme {
        vk,
        mode_toggle_chord,
    }
}

/// Authoritative composition state driven strictly by our IMM message lifecycle.
/// Never falls back to `ImmGetCompositionStringW(GCS_COMPSTR) > 0`, which TSF/CUAS
/// IMEs (such as WeType and Microsoft Pinyin) frequently leave non-empty after
/// committing or ending a composition.
fn has_live_composition() -> bool {
    read_local(|s| s.composing && !s.preedit_empty)
}

/// Checks whether the active IMM context currently holds a non-empty preedit
/// string. Used strictly in the negative direction while `Local.composing` is
/// already true so an orphaned `composing == true` (when TSF/CUAS omits
/// `WM_IME_ENDCOMPOSITION`) can self-heal without falsely treating stale
/// post-commit `GCS_COMPSTR` buffers as active compositions.
/// Backspace, Enter, and Escape are never silent no-ops inside a live IME
/// composition - they always mutate/commit/cancel preedit or close candidates.
/// Never let stale Win11 TSF/CUAS `GCS_COMPSTR` bytes suppress healing for
/// these editing keys when `TranslateMessage` produced zero IME output.
fn active_composition_consumed(
    real_vk: u16,
    output_changed: bool,
    queued_output: bool,
    has_imm_compstr: impl FnOnce() -> bool,
) -> bool {
    output_changed || queued_output || (!matches!(real_vk, 0x08 | 0x0d | 0x1b) && has_imm_compstr())
}

fn has_live_imm_compstr(hwnd: HWND) -> bool {
    let Some(input) = InputContext::get(hwnd) else {
        return false;
    };
    // SAFETY: read-only byte-length query for the active IMC composition string.
    unsafe { ImmGetCompositionStringW(input.1, GCS_COMPSTR, None, 0) > 0 }
}

pub(crate) fn diagnostic_state(hwnd: HWND) -> (bool, bool, bool) {
    let _scope = viewer::enter_window(hwnd);
    let suspended = viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some();
    let (composing, preedit_empty) = read_local(|s| (s.composing, s.preedit_empty));
    (composing, preedit_empty, suspended)
}

fn has_queued_ime_output(hwnd: HWND, mode_toggle_chord: bool, include_end: bool) -> bool {
    let mut queued = MSG::default();
    // SAFETY: read-only queue inspection for this GUI thread's surface HWND.
    unsafe {
        if PeekMessageW(
            &mut queued,
            Some(hwnd),
            WM_IME_STARTCOMPOSITION,
            WM_IME_STARTCOMPOSITION,
            PM_NOREMOVE,
        )
        .as_bool()
            || PeekMessageW(
                &mut queued,
                Some(hwnd),
                WM_IME_COMPOSITION,
                WM_IME_COMPOSITION,
                PM_NOREMOVE,
            )
            .as_bool()
            || (include_end
                && PeekMessageW(
                    &mut queued,
                    Some(hwnd),
                    WM_IME_ENDCOMPOSITION,
                    WM_IME_ENDCOMPOSITION,
                    PM_NOREMOVE,
                )
                .as_bool())
            || PeekMessageW(
                &mut queued,
                Some(hwnd),
                WM_IME_CHAR,
                WM_IME_CHAR,
                PM_NOREMOVE,
            )
            .as_bool()
            || PeekMessageW(
                &mut queued,
                Some(hwnd),
                WM_DEADCHAR,
                WM_DEADCHAR,
                PM_NOREMOVE,
            )
            .as_bool()
            || PeekMessageW(
                &mut queued,
                Some(hwnd),
                WM_SYSDEADCHAR,
                WM_SYSDEADCHAR,
                PM_NOREMOVE,
            )
            .as_bool()
        {
            return true;
        }
        if PeekMessageW(
            &mut queued,
            Some(hwnd),
            WM_IME_NOTIFY,
            WM_IME_NOTIFY,
            PM_NOREMOVE,
        )
        .as_bool()
        {
            let kind = queued.wParam.0 as u32;
            if matches!(kind, IMN_OPENCANDIDATE | IMN_CHANGECANDIDATE)
                || (include_end && kind == IMN_CLOSECANDIDATE)
                || (mode_toggle_chord
                    && matches!(
                        kind,
                        IMN_SETOPENSTATUS | IMN_SETCONVERSIONMODE | IMN_SETSENTENCEMODE
                    ))
            {
                return true;
            }
        }
        if PeekMessageW(&mut queued, Some(hwnd), WM_CHAR, WM_CHAR, PM_NOREMOVE).as_bool() {
            let unit = queued.wParam.0;
            if unit >= 0x20 && unit != 0x7f {
                return true;
            }
        }
    }
    false
}

fn drain_declined_messages(hwnd: HWND, real_vk: u16, flags: isize, sys_key: bool) {
    let mut queued = MSG::default();
    let expected_scan = (flags as u32 >> 16) & 0x1ff;
    // SAFETY: removes only non-printable control WM_CHAR messages, WM_SYSCHAR
    // for declined Alt chords, or a duplicate replacement WM_KEYDOWN posted by
    // CUAS for the exact same declined key on this surface HWND.
    unsafe {
        while PeekMessageW(&mut queued, Some(hwnd), WM_CHAR, WM_CHAR, PM_NOREMOVE).as_bool() {
            let unit = queued.wParam.0;
            if unit < 0x20 || unit == 0x7f {
                let _ = PeekMessageW(&mut queued, Some(hwnd), WM_CHAR, WM_CHAR, PM_REMOVE);
            } else {
                break;
            }
        }
        if sys_key {
            while PeekMessageW(&mut queued, Some(hwnd), WM_SYSCHAR, WM_SYSCHAR, PM_REMOVE).as_bool()
            {
            }
        }
        let down_msg = if sys_key { WM_SYSKEYDOWN } else { WM_KEYDOWN };
        if PeekMessageW(&mut queued, Some(hwnd), down_msg, down_msg, PM_NOREMOVE).as_bool() {
            let queued_scan = (queued.lParam.0 as u32 >> 16) & 0x1ff;
            if queued.wParam.0 == usize::from(real_vk)
                && (expected_scan == 0 || queued_scan == expected_scan)
            {
                let _ = PeekMessageW(&mut queued, Some(hwnd), down_msg, down_msg, PM_REMOVE);
            }
        }
    }
}

fn key_owner_with_modifiers(
    hwnd: HWND,
    msg: u32,
    vk: usize,
    flags: isize,
    ctrl: bool,
    alt: bool,
    shift: bool,
) -> (KeyOwner, Option<KeyProbe>) {
    let raw_vk = vk as u16;
    let resolved_vk = resolve_real_vk(hwnd, raw_vk, flags);
    if let Some(media_vk) = resolved_vk.filter(|&k| is_local_hardware_media_vk(k)) {
        // Bypass TranslateMessage and IME swallowing so surface_proc hands the
        // key straight to DefWindowProcW for client-local volume/SMTC handling.
        return (KeyOwner::Remote(media_vk), None);
    }
    let tag = key_tag(resolved_vk.unwrap_or(raw_vk), flags);
    let physical = viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some();
    let pending_lease = read_local(|state| state.pending_lease && state.editor.is_none());

    if physical || pending_lease {
        let real_vk = resolved_vk.unwrap_or(raw_vk);
        // While HIMC stays attached without a ready remote editor (opening,
        // retrying, or desktop idle), keep modifier/lock keys (e.g. Shift for
        // local IME EN/CN toggle) reaching local IME via Both, while routing
        // every ordinary key directly to the remote so no WM_CHAR is dropped.
        let fallback = if !physical && is_modifier_or_lock_vk(real_vk) {
            KeyOwner::Both(real_vk)
        } else {
            KeyOwner::Remote(real_vk)
        };
        let owner = write_local(|state| {
            if matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
                return state.held.remove(&tag).unwrap_or(fallback);
            }
            if flags as usize & (1 << 30) != 0
                && let Some(existing) = state.held.get(&tag)
            {
                return *existing;
            }
            state.echo.clear();
            state.char_echo.clear();
            state.local_key = false;
            state.held.insert(tag, fallback);
            fallback
        });
        return (owner, None);
    }

    if matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
        let fallback = if let Some(real_vk) = resolved_vk.filter(|&k| is_modifier_or_lock_vk(k)) {
            // Never let an active-composition fallback swallow a modifier/lock
            // key-up from the remote host if `held` missed the down entry.
            KeyOwner::Both(real_vk)
        } else if has_live_composition() {
            KeyOwner::Local
        } else {
            match classify_key_outside_composition(
                raw_vk,
                resolved_vk,
                msg == WM_SYSKEYUP,
                ctrl,
                alt,
                shift,
            ) {
                NonComposingRoute::LocalIme => KeyOwner::Local,
                NonComposingRoute::DirectRemote(real_vk) => KeyOwner::Remote(real_vk),
                NonComposingRoute::TranslateAndRemote(real_vk) => KeyOwner::Both(real_vk),
                NonComposingRoute::ProbeIme { .. } => KeyOwner::Local,
            }
        };
        let owner = write_local(|state| state.held.remove(&tag).unwrap_or(fallback));
        return (owner, None);
    }

    if flags as usize & (1 << 30) != 0
        && let Some(existing) = read_local(|state| state.held.get(&tag).copied())
    {
        return (existing, None);
    }

    let (owner, probe) = if has_live_composition() {
        let probe = resolved_vk.filter(|&vk| !is_ime_protocol_vk(vk)).map(|vk| {
            KeyProbe::ActiveComposition {
                vk,
                modifier: is_modifier_or_lock_vk(vk),
            }
        });
        (KeyOwner::Local, probe)
    } else {
        match classify_key_outside_composition(
            raw_vk,
            resolved_vk,
            msg == WM_SYSKEYDOWN,
            ctrl,
            alt,
            shift,
        ) {
            NonComposingRoute::LocalIme => (KeyOwner::Local, None),
            NonComposingRoute::DirectRemote(real_vk) => (KeyOwner::Remote(real_vk), None),
            NonComposingRoute::TranslateAndRemote(real_vk) => (KeyOwner::Both(real_vk), None),
            NonComposingRoute::ProbeIme {
                vk,
                mode_toggle_chord,
            } => (
                KeyOwner::Local,
                Some(KeyProbe::OutsideComposition {
                    vk,
                    mode_toggle_chord,
                }),
            ),
        }
    };

    write_local(|state| {
        state.echo.clear();
        state.char_echo.clear();
        state.local_key = owner.is_local_only();
        state.held.insert(tag, owner);
    });
    (owner, probe)
}

fn key_owner(hwnd: HWND, msg: u32, vk: usize, flags: isize) -> (KeyOwner, Option<KeyProbe>) {
    let (ctrl, alt, shift) = modifier_state();
    key_owner_with_modifiers(hwnd, msg, vk, flags, ctrl, alt, shift)
}

fn key_route(hwnd: HWND, msg: u32, vk: usize, flags: isize) -> bool {
    key_owner(hwnd, msg, vk, flags).0.is_local_only()
}

/// Preserve the routing decision across TranslateMessage's synchronous callbacks.
pub(crate) fn dispatch(message: &MSG) {
    let _scope = viewer::enter_window(message.hwnd);
    if viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some()
    {
        let mut dispatched = *message;
        if is_key(dispatched.message)
            && dispatched.wParam.0 == usize::from(VK_PROCESSKEY.0)
            && let Some(real_vk) =
                resolve_real_vk(dispatched.hwnd, VK_PROCESSKEY.0, dispatched.lParam.0)
        {
            dispatched.wParam = WPARAM(usize::from(real_vk));
        }
        // SAFETY: the caller removed this surface's own message. Remote keys
        // must not be translated into a second, local character stream.
        unsafe { DispatchMessageW(&dispatched) };
        return;
    }
    let key = is_key(message.message);
    let (mut owner, probe) = if key {
        key_owner(
            message.hwnd,
            message.message,
            message.wParam.0,
            message.lParam.0,
        )
    } else {
        (KeyOwner::Remote(0), None)
    };
    let sys_key = message.message == WM_SYSKEYDOWN;
    let seq_before = probe.map(|_| read_local(|s| (s.ime_output_seq, s.ime_mode_seq)));
    // SAFETY: the caller removed this unmodified message from its own GUI queue.
    unsafe {
        if !key || owner.needs_translate() {
            let _ = TranslateMessage(message);
        }
        if let (Some(probe), Some((out_before, mode_before))) = (probe, seq_before) {
            match probe {
                KeyProbe::OutsideComposition {
                    vk: real_vk,
                    mode_toggle_chord,
                } => {
                    let consumed = read_local(|s| {
                        s.ime_output_seq != out_before
                            || (mode_toggle_chord && s.ime_mode_seq != mode_before)
                    }) || has_live_composition()
                        || has_queued_ime_output(message.hwnd, mode_toggle_chord, false);
                    if !consumed {
                        // Local IME declined this VK_PROCESSKEY outside composition:
                        // clean up any non-printable control char or duplicate CUAS
                        // keydown and forward the resolved VK remotely.
                        drain_declined_messages(message.hwnd, real_vk, message.lParam.0, sys_key);
                        let tag = key_tag(real_vk, message.lParam.0);
                        owner = KeyOwner::Remote(real_vk);
                        write_local(|state| {
                            state.local_key = false;
                            state.held.insert(tag, owner);
                        });
                    }
                }
                KeyProbe::ActiveComposition {
                    vk: real_vk,
                    modifier,
                } => {
                    let consumed = active_composition_consumed(
                        real_vk,
                        read_local(|s| s.ime_output_seq != out_before),
                        has_queued_ime_output(message.hwnd, false, true),
                        || has_live_imm_compstr(message.hwnd),
                    );
                    if !consumed {
                        // Local composition flag was orphaned (e.g. TSF/CUAS
                        // ended composition without WM_IME_ENDCOMPOSITION):
                        // clear stale state and forward the key remotely.
                        crate::log_diagnostic(&format!(
                            "native_ime_healed_stale_composition vk=0x{real_vk:02x} raw=0x{:02x}",
                            message.wParam.0 as u16
                        ));
                        drain_declined_messages(message.hwnd, real_vk, message.lParam.0, sys_key);
                        let tag = key_tag(real_vk, message.lParam.0);
                        owner = if modifier {
                            KeyOwner::Both(real_vk)
                        } else {
                            KeyOwner::Remote(real_vk)
                        };
                        write_local(|state| {
                            state.composing = false;
                            state.preedit_empty = false;
                            state.local_key = false;
                            state.held.insert(tag, owner);
                        });
                    }
                }
            }
        }
        let local_only = key && owner.is_local_only();
        let mut dispatched = *message;
        if let Some(real_vk) = owner.remote_vk()
            && dispatched.wParam.0 == usize::from(VK_PROCESSKEY.0)
        {
            dispatched.wParam = WPARAM(usize::from(real_vk));
        }
        let previous = viewer::surface_context()
            .ime
            .dispatch
            .replace(key.then_some((
                dispatched.message,
                dispatched.wParam.0,
                dispatched.lParam.0,
                local_only,
            )));
        DispatchMessageW(&dispatched);
        viewer::surface_context().ime.dispatch.set(previous);
    }
}

fn character(editor: Editor, unit: u16, ime_char: bool) {
    let result = write_local(|s| {
        let echo = if ime_char {
            &mut s.echo
        } else {
            &mut s.char_echo
        };
        if echo.front() == Some(&unit) {
            echo.pop_front();
            return None;
        }
        echo.clear();
        // Focus/authority transitions clear local_key. Delayed WM_IME_CHAR
        // from the previous field must not become an insert in the next one.
        // Only suppress non-IME WM_CHAR while a non-empty preedit is active.
        if (!s.local_key && !s.composing) || (!ime_char && s.composing && !s.preedit_empty) {
            return None;
        }
        if ime_char && s.char_echo.len() < MAX_TEXT {
            s.char_echo.push_back(unit);
        }
        match unit {
            0xd800..=0xdbff => {
                s.surrogate = Some(unit);
                None
            }
            0xdc00..=0xdfff => s.surrogate.take().map(|first| vec![first, unit]),
            _ => {
                s.surrogate = None;
                (unit >= 0x20 && unit != 0x7f).then(|| vec![unit])
            }
        }
    });
    if let Some(units) = result {
        viewer::enqueue(Event::Ime(editor, Edit::Result(units)));
    }
}

/// # Safety
/// Arguments must come directly from the owning mapped surface's WndProc.
pub(crate) unsafe fn message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    if viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some()
    {
        // Per-key ownership survives a raw/IME transition until the matching UP.
        if msg == WM_KILLFOCUS {
            viewer::surface_context().last_click.set(None);
            write_local(|s| s.held.clear());
        }
        if is_key(msg) && key_route(hwnd, msg, w.0, l.0) {
            return Some(LRESULT(0));
        }
        return None;
    }
    let done = Some(LRESULT(0));
    if is_key(msg) {
        let local = viewer::surface_context()
            .ime
            .dispatch
            .get()
            .filter(|(m, v, f, _)| (*m, *v, *f) == (msg, w.0, l.0))
            .map(|(_, _, _, local)| local)
            .unwrap_or_else(|| key_route(hwnd, msg, w.0, l.0));
        // SAFETY: forward local IME keys to Windows with the original arguments.
        return local.then(|| unsafe { DefWindowProcW(hwnd, msg, w, l) });
    }
    let editor = read_local(|s| s.editor);
    match msg {
        WM_WINDOWPOSCHANGED => {
            reposition(hwnd);
            None
        }
        WM_KILLFOCUS => {
            viewer::surface_context().last_click.set(None);
            write_local(|s| s.held.clear());
            sync(hwnd, None, None, None);
            None
        }
        WM_IME_SETCONTEXT if w.0 == 0 => {
            write_local(|s| s.applied_native_ui = None);
            // ImmAssociateContext itself can deliver this message synchronously.
            update_document(hwnd, None, None, None, false, 0);
            None
        }
        WM_IME_SETCONTEXT => {
            let (suppress, caret) = read_local(|s| {
                (
                    should_suppress_ime_composition_window(s.editor, s.pending_lease),
                    effective_placement(hwnd, s).map(|p| p.caret),
                )
            });
            write_local(|s| s.applied_native_ui = Some(suppress));
            if let Some(caret) = caret {
                set_position(hwnd, Some(caret), 0xf, true);
            }
            if suppress {
                // SAFETY: only the default preedit window is suppressed, candidates remain local.
                Some(unsafe {
                    DefWindowProcW(
                        hwnd,
                        msg,
                        w,
                        LPARAM(l.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize)),
                    )
                })
            } else {
                None
            }
        }
        WM_IME_STARTCOMPOSITION => {
            write_local(|s| s.ime_output_seq = s.ime_output_seq.wrapping_add(1));
            // SAFETY: GetFocus reads only the current GUI thread's focused HWND.
            let Some(editor) = editor.filter(|_| unsafe { GetFocus() } == hwnd) else {
                viewer::enqueue(Event::ImeUnavailable);
                cancel(hwnd);
                return done;
            };
            let caret = write_local(|s| {
                s.composing = true;
                s.preedit_empty = false;
                s.local_key = true;
                s.cursor = 0;
                s.echo.clear();
                effective_placement(hwnd, s).map(|p| p.caret)
            });
            set_position(hwnd, caret, 0xf, caret.is_some());
            viewer::enqueue(Event::Ime(editor, Edit::Start));
            editor.native_composition.then_some(LRESULT(0))
        }
        WM_IME_COMPOSITION => {
            let Some(editor) = editor.filter(|_| read_local(|s| s.composing)) else {
                return done;
            };
            let Some(input) = InputContext::get(hwnd) else {
                return done;
            };
            let flags = l.0 as u32;
            let invalid = || {
                write_local(|s| {
                    s.composing = false;
                    s.preedit_empty = false;
                });
                viewer::enqueue(Event::Ime(editor, Edit::End));
                cancel(hwnd);
            };
            if flags & GCS_RESULTSTR.0 != 0 {
                let Some(text) = units(input.1, GCS_RESULTSTR) else {
                    invalid();
                    return done;
                };
                if !text.is_empty() {
                    write_local(|s| s.ime_output_seq = s.ime_output_seq.wrapping_add(1));
                }
                write_local(|s| {
                    s.echo = text.iter().copied().collect();
                    s.char_echo = s.echo.clone();
                });
                viewer::enqueue(Event::Ime(editor, Edit::Result(text)));
            }
            let preedit_flags = flags
                & (GCS_COMPSTR.0
                    | GCS_COMPATTR.0
                    | GCS_COMPCLAUSE.0
                    | GCS_CURSORPOS.0
                    | GCS_DELTASTART.0);
            if preedit_flags != 0 {
                let Some(edit) = preedit(input.1) else {
                    invalid();
                    return done;
                };
                let empty_preedit = edit.text.is_empty();
                write_local(|s| {
                    if !empty_preedit || !s.preedit_empty {
                        s.ime_output_seq = s.ime_output_seq.wrapping_add(1);
                    }
                    s.cursor = edit.cursor;
                    s.preedit_empty = empty_preedit;
                });
                viewer::enqueue(Event::Ime(editor, Edit::Update(edit)));
                if !editor.native_composition {
                    // SAFETY: EDIT fallback uses local inline UI. Only preedit flags reach
                    // DefWindowProc, so the committed string cannot generate a second insert.
                    return Some(unsafe {
                        DefWindowProcW(hwnd, msg, w, LPARAM(preedit_flags as isize))
                    });
                }
            } else if flags & GCS_RESULTSTR.0 != 0 {
                write_local(|s| s.preedit_empty = true);
            }
            if flags == 0 {
                viewer::enqueue(Event::Ime(editor, Edit::End));
                write_local(|s| {
                    s.composing = false;
                    s.preedit_empty = false;
                });
                if !editor.native_composition {
                    // SAFETY: forward composition clear to default IMM UI window.
                    return Some(unsafe { DefWindowProcW(hwnd, msg, w, l) });
                }
            }
            done
        }
        WM_IME_ENDCOMPOSITION => {
            let active = write_local(|s| {
                s.preedit_empty = false;
                let was_active = std::mem::take(&mut s.composing);
                if was_active {
                    s.ime_output_seq = s.ime_output_seq.wrapping_add(1);
                }
                was_active
            });
            if active && let Some(editor) = editor {
                viewer::enqueue(Event::Ime(editor, Edit::End));
            }
            None
        }
        WM_DEADCHAR | WM_SYSDEADCHAR => {
            write_local(|s| s.ime_output_seq = s.ime_output_seq.wrapping_add(1));
            done
        }
        WM_IME_CHAR | WM_CHAR => {
            if msg == WM_IME_CHAR || (w.0 >= 0x20 && w.0 != 0x7f) {
                write_local(|s| s.ime_output_seq = s.ime_output_seq.wrapping_add(1));
            }
            // SAFETY: only the focused mapped surface accepts local character messages.
            if let Some(editor) = editor.filter(|_| unsafe { GetFocus() } == hwnd)
                && let Ok(unit) = u16::try_from(w.0)
            {
                character(editor, unit, msg == WM_IME_CHAR);
            }
            done
        }
        WM_SYSCHAR => done,
        WM_IME_NOTIFY
            if w.0 == IMN_OPENCANDIDATE as usize || w.0 == IMN_CHANGECANDIDATE as usize =>
        {
            write_local(|s| s.ime_output_seq = s.ime_output_seq.wrapping_add(1));
            let caret = read_local(|s| effective_placement(hwnd, s).map(|p| p.caret));
            set_position(hwnd, caret, l.0 as u32, caret.is_some());
            None
        }
        WM_IME_NOTIFY if w.0 == IMN_CLOSECANDIDATE as usize => {
            write_local(|s| {
                if s.composing {
                    s.ime_output_seq = s.ime_output_seq.wrapping_add(1);
                }
            });
            None
        }
        WM_IME_NOTIFY
            if w.0 == IMN_SETOPENSTATUS as usize
                || w.0 == IMN_SETCONVERSIONMODE as usize
                || w.0 == IMN_SETSENTENCEMODE as usize =>
        {
            write_local(|s| s.ime_mode_seq = s.ime_mode_seq.wrapping_add(1));
            None
        }
        WM_IME_REQUEST => {
            // SAFETY: these are documented synchronous pointer messages to our WndProc.
            Some(unsafe { request(hwnd, w.0, l.0) })
        }
        _ => None,
    }
}

unsafe fn request(hwnd: HWND, kind: usize, param: isize) -> LRESULT {
    if kind == IMR_DOCUMENTFEED as usize {
        return read_local(|s| {
            let Some(feed) = s.feed.as_ref() else {
                return LRESULT(0);
            };
            let bytes = size_of::<RECONVERTSTRING>() + feed.text.len() * 2;
            if param == 0 {
                return LRESULT(bytes as isize);
            }
            let [start, length] = feed.composition.unwrap_or(feed.selection);
            // SAFETY: IMR_DOCUMENTFEED supplies writable storage with its capacity in
            // dwSize. Offset fields are bytes and lengths are UTF-16 code units.
            unsafe {
                let ptr = param as *mut RECONVERTSTRING;
                if ptr.cast::<u32>().read_unaligned() < bytes as u32 {
                    return LRESULT(0);
                }
                ptr.write_unaligned(RECONVERTSTRING {
                    dwSize: bytes as u32,
                    dwVersion: 0,
                    dwStrLen: feed.text.len() as u32,
                    dwStrOffset: size_of::<RECONVERTSTRING>() as u32,
                    dwCompStrLen: length,
                    dwCompStrOffset: 2 * start,
                    dwTargetStrLen: length,
                    dwTargetStrOffset: 2 * start,
                });
                std::ptr::copy_nonoverlapping(
                    feed.text.as_ptr().cast::<u8>(),
                    ptr.add(1).cast::<u8>(),
                    feed.text.len() * 2,
                );
            }
            LRESULT(param)
        });
    }
    if kind == IMR_QUERYCHARPOSITION as usize && param != 0 {
        // SAFETY: IMR_QUERYCHARPOSITION supplies a caller-sized in/out structure.
        let ptr = param as *mut IMECHARPOSITION;
        // SAFETY: the mandatory first field is dwSize. Avoid referencing the
        // remaining structure before the IME has provided enough storage.
        if unsafe { ptr.cast::<u32>().read_unaligned() } < size_of::<IMECHARPOSITION>() as u32 {
            return LRESULT(0);
        }
        // SAFETY: the input length now covers the aligned Win32 ABI structure.
        let query = unsafe { &mut *ptr };
        let (placement, valid_pos) = read_local(|s| {
            // Windows 11 TSF/CUAS IMEs (such as Microsoft Pinyin) query
            // IMR_QUERYCHARPOSITION for both start (0) and end (len) of the
            // preedit during TranslateMessage *before* WM_IME_COMPOSITION
            // updates `s.cursor`, as well as when moving the caret inside
            // preedit. Answering any in-range character offset during an active
            // composition with the live remote caret keeps CUAS from falling
            // back to `(0, 0)` on the client screen.
            let valid = query.dwCharPos == 0 || (s.composing && query.dwCharPos <= MAX_TEXT as u32);
            (effective_placement(hwnd, s), valid)
        });
        if valid_pos
            && let Some(ImePlacement {
                caret,
                document: [l, t, r, b],
            }) = placement
        {
            // SAFETY: read-only DPI query on our viewer HWND.
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let [left, top, _, bottom] = normalize_caret_rect_for_dpi(dpi, caret);
            let mut at = POINT { x: left, y: top };
            let mut begin = POINT { x: l, y: t };
            let mut end = POINT { x: r, y: b };
            // SAFETY: all points are relative to our PMv2 surface, including
            // negative coordinates for an owned dialog extending past its root.
            unsafe {
                if ClientToScreen(hwnd, &mut begin).as_bool()
                    && ClientToScreen(hwnd, &mut end).as_bool()
                    && ClientToScreen(hwnd, &mut at).as_bool()
                {
                    query.pt = at;
                    query.cLineHeight = bottom.abs_diff(top).max(1);
                    query.rcDocument = RECT {
                        left: begin.x,
                        top: begin.y,
                        right: end.x,
                        bottom: end.y,
                    };
                    return LRESULT(1);
                }
            }
        }
    }
    LRESULT(0)
}
