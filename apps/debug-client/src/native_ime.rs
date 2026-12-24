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
            KeyboardAndMouse::{GetFocus, VK_PROCESSKEY},
        },
        WindowsAndMessaging::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOwner {
    Local,
    Remote,
    /// A `VK_PROCESSKEY` that the local IME declined to consume outside an
    /// active composition; forward the resolved virtual key (`ImmGetVirtualKey`)
    /// across initial down, repeats, and up.
    RemotePassthrough(u16),
}

impl KeyOwner {
    fn is_local(self) -> bool {
        matches!(self, Self::Local)
    }
}

#[derive(Default)]
struct Local {
    editor: Option<Editor>,
    composing: bool,
    /// Set when `WM_IME_COMPOSITION` explicitly empties or commits preedit
    /// before `WM_IME_ENDCOMPOSITION` arrives, preventing stale `composing`
    /// from swallowing subsequent control keys such as Backspace.
    preedit_empty: bool,
    /// Monotonic counter bumped on any synchronous IME composition/character/UI
    /// message so `dispatch` can detect whether `TranslateMessage` consumed a
    /// non-composing `VK_PROCESSKEY`.
    ime_activity: u64,
    placement: Option<ImePlacement>,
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
        update_document(hwnd, None, None, None, false);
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

fn effective_placement(hwnd: HWND, s: &Local) -> Option<ImePlacement> {
    if let Some(placement) = s.placement {
        return Some(placement);
    }
    s.editor?;
    let [x, y] = viewer::surface_context().last_click.get()?;
    // SAFETY: read-only DPI and client bounds queries on the viewer HWND.
    let (line_h, doc) = unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let line_h = ((dpi * 20) / 96).max(16);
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
    let dpi = dpi.max(96) as i32;
    let default_h = ((dpi * 20) / 96).max(16);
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

pub(crate) fn reposition_if_composing(hwnd: HWND) {
    let _scope = viewer::enter_window(hwnd);
    let composing = read_local(|s| s.composing);
    if composing {
        reposition(hwnd);
    }
}

pub(crate) fn sync(
    hwnd: HWND,
    editor: Option<Editor>,
    context: Option<&Context>,
    placement: Option<ImePlacement>,
) {
    let _scope = viewer::enter_window(hwnd);
    // Native focus notifications can be in flight while the protocol queue
    // drains. Never repopulate an unfocused window's local document cache.
    // SAFETY: this queries the focus of the surface's owning thread.
    let editor = editor.filter(|_| unsafe { GetFocus() } == hwnd);
    if editor.is_none() {
        physical_only(hwnd, true);
        return;
    }
    let was_suspended = viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some();
    let prev_native = read_local(|s| s.editor.map(|e| e.native_composition));
    // Populate `state.editor` before restoring the HIMC so the synchronous
    // WM_IME_SETCONTEXT from ImmAssociateContext observes `native_composition`
    // and suppresses ISC_SHOWUICOMPOSITIONWINDOW immediately.
    if was_suspended {
        write_local(|s| s.editor = editor);
        physical_only(hwnd, false);
    }
    update_document(hwnd, editor, context, placement, was_suspended);
    if !was_suspended && prev_native != editor.map(|e| e.native_composition) {
        // SAFETY: Re-notify Windows' default IME UI window when switching
        // between inline remote preedit and local fallback composition.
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

fn update_document(
    hwnd: HWND,
    editor: Option<Editor>,
    context: Option<&Context>,
    placement: Option<ImePlacement>,
    force_changed: bool,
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
        }
        state.editor = editor;
        // RichEdit and other TSF editors briefly report clipped/null caret rects
        // while re-laying out an active preedit. Keep the last confirmed placement
        // for the same live editor so the local candidate window does not jump.
        let resolved_placement = match (changed, state.composing, placement) {
            (false, true, None) => state.placement,
            _ => placement,
        };
        let place = state.placement != resolved_placement || changed;
        state.placement = resolved_placement;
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
        let caret = read_local(|s| effective_placement(hwnd, s).map(|p| p.caret));
        set_position(hwnd, caret, 0xf, caret.is_some());
    }
    if let Some(scopes) = scopes {
        input_scopes::apply(hwnd, &scopes);
    }
}

fn is_key(message: u32) -> bool {
    matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
}
fn key_tag(vk: usize, flags: isize) -> u32 {
    let scan = (flags as u32 >> 16) & 0x1ff;
    if scan == 0 {
        0x10000 | (vk as u16 as u32)
    } else {
        scan
    }
}

fn can_probe_declined_processkey(vk: u16) -> bool {
    vk != 0
        && !matches!(
            vk,
            // IME protocol / mode keys always belong to the local IME.
            0x15..=0x1a
                | 0x1c..=0x1f
                | 0xe5
                | 0xe7
                | 0xf0..=0xf5
                // Standalone modifier and lock keys (e.g. Shift toggling CN/EN on
                // key-up in Microsoft Pinyin) must keep TranslateMessage on WM_KEYUP.
                | 0x10..=0x12
                | 0x14
                | 0x5b..=0x5c
                | 0x90..=0x91
                | 0xa0..=0xa5
        )
}

fn has_live_composition(hwnd: HWND) -> bool {
    read_local(|s| s.composing && !s.preedit_empty)
        || InputContext::get(hwnd).is_some_and(|input| {
            // SAFETY: queries the length of this surface's local preedit.
            unsafe { ImmGetCompositionStringW(input.1, GCS_COMPSTR, None, 0) > 0 }
        })
}

fn has_queued_ime_output(hwnd: HWND) -> bool {
    let mut queued = MSG::default();
    // SAFETY: read-only queue inspection for this GUI thread's surface HWND.
    unsafe {
        if PeekMessageW(
            &mut queued,
            Some(hwnd),
            WM_IME_STARTCOMPOSITION,
            WM_IME_COMPOSITION,
            PM_NOREMOVE,
        )
        .as_bool()
            || PeekMessageW(
                &mut queued,
                Some(hwnd),
                WM_IME_NOTIFY,
                WM_IME_NOTIFY,
                PM_NOREMOVE,
            )
            .as_bool()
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
        if PeekMessageW(&mut queued, Some(hwnd), WM_CHAR, WM_CHAR, PM_NOREMOVE).as_bool() {
            let unit = queued.wParam.0;
            if unit >= 0x20 && unit != 0x7f {
                return true;
            }
        }
    }
    false
}

fn drain_declined_char(hwnd: HWND, sys_key: bool) {
    let mut queued = MSG::default();
    // SAFETY: removes only non-printable control WM_CHAR messages (or WM_SYSCHAR
    // for declined Alt+<key> shortcuts) posted by TranslateMessage for a declined
    // VK_PROCESSKEY on this surface HWND.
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
    }
}

fn key_owner(hwnd: HWND, msg: u32, vk: usize, flags: isize) -> KeyOwner {
    let tag = key_tag(vk, flags);
    let physical = viewer::surface_context()
        .ime
        .suspended_context
        .get()
        .is_some();
    let local = !physical
        && (matches!(vk,0x15..=0x1a|0x1c..=0x1f|0xe5|0xe7|0xf0..=0xf5)
            || has_live_composition(hwnd));
    let fallback = if local {
        KeyOwner::Local
    } else {
        KeyOwner::Remote
    };
    write_local(|state| {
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
        state.local_key = local;
        state.held.insert(tag, fallback);
        fallback
    })
}

fn key_route(hwnd: HWND, msg: u32, vk: usize, flags: isize) -> bool {
    key_owner(hwnd, msg, vk, flags).is_local()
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
        // SAFETY: the caller removed this surface's own message. Remote keys
        // must not be translated into a second, local character stream.
        unsafe { DispatchMessageW(message) };
        return;
    }
    let key = is_key(message.message);
    let was_composing = key && has_live_composition(message.hwnd);
    let owner = if key {
        key_owner(
            message.hwnd,
            message.message,
            message.wParam.0,
            message.lParam.0,
        )
    } else {
        KeyOwner::Remote
    };
    let mut local = key && owner.is_local();
    let mut dispatched = *message;
    if let KeyOwner::RemotePassthrough(real_vk) = owner
        && dispatched.wParam.0 == usize::from(VK_PROCESSKEY.0)
    {
        dispatched.wParam = WPARAM(usize::from(real_vk));
    }
    let sys_key = message.message == WM_SYSKEYDOWN;
    let probe_vk = if matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN)
        && local
        && !was_composing
        && message.wParam.0 == usize::from(VK_PROCESSKEY.0)
    {
        // SAFETY: read-only IMM query for the original VK behind VK_PROCESSKEY
        // before TranslateMessage processes it.
        let vk = unsafe { ImmGetVirtualKey(message.hwnd) } as u16;
        can_probe_declined_processkey(vk).then_some(vk)
    } else {
        None
    };
    let activity_before = probe_vk.map(|_| read_local(|s| s.ime_activity));
    // SAFETY: the caller removed this unmodified message from its own GUI queue.
    unsafe {
        if !key || local {
            let _ = TranslateMessage(message);
        }
        if let (Some(real_vk), Some(before)) = (probe_vk, activity_before)
            && read_local(|s| s.ime_activity == before)
            && !has_live_composition(message.hwnd)
            && !has_queued_ime_output(message.hwnd)
        {
            // Windows 11 CUAS/Microsoft Pinyin intercepts shortcuts (such as Ctrl+A,
            // Ctrl+C/V/Z, Alt+<key>, F1..F24) and editing/navigation keys as
            // VK_PROCESSKEY outside composition and declines to consume them.
            // Forward the resolved virtual key to the remote app instead of
            // swallowing both VK_PROCESSKEY and its control WM_CHAR.
            drain_declined_char(message.hwnd, sys_key);
            let tag = key_tag(message.wParam.0, message.lParam.0);
            write_local(|state| {
                state.local_key = false;
                state.held.insert(tag, KeyOwner::RemotePassthrough(real_vk));
            });
            local = false;
            dispatched.wParam = WPARAM(usize::from(real_vk));
        }
        let previous = viewer::surface_context()
            .ime
            .dispatch
            .replace(key.then_some((
                dispatched.message,
                dispatched.wParam.0,
                dispatched.lParam.0,
                local,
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
        if (!s.local_key && !s.composing) || (!ime_char && s.composing) {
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
            write_local(|s| s.held.clear());
            sync(hwnd, None, None, None);
            None
        }
        WM_IME_SETCONTEXT if w.0 == 0 => {
            // ImmAssociateContext itself can deliver this message synchronously.
            update_document(hwnd, None, None, None, false);
            None
        }
        WM_IME_SETCONTEXT if editor.is_some_and(|e| e.native_composition) => {
            // SAFETY: only the default preedit window is suppressed, candidates remain local.
            Some(unsafe {
                DefWindowProcW(
                    hwnd,
                    msg,
                    w,
                    LPARAM(l.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize)),
                )
            })
        }
        WM_IME_STARTCOMPOSITION => {
            write_local(|s| s.ime_activity = s.ime_activity.wrapping_add(1));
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
            write_local(|s| s.ime_activity = s.ime_activity.wrapping_add(1));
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
                s.ime_activity = s.ime_activity.wrapping_add(1);
                s.preedit_empty = false;
                std::mem::take(&mut s.composing)
            });
            if active && let Some(editor) = editor {
                viewer::enqueue(Event::Ime(editor, Edit::End));
            }
            None
        }
        WM_IME_CHAR | WM_CHAR => {
            if msg == WM_IME_CHAR || (w.0 >= 0x20 && w.0 != 0x7f) {
                write_local(|s| s.ime_activity = s.ime_activity.wrapping_add(1));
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
            write_local(|s| s.ime_activity = s.ime_activity.wrapping_add(1));
            let caret = read_local(|s| effective_placement(hwnd, s).map(|p| p.caret));
            set_position(hwnd, caret, l.0 as u32, caret.is_some());
            None
        }
        WM_IME_NOTIFY
            if w.0 == IMN_SETOPENSTATUS as usize
                || w.0 == IMN_SETCONVERSIONMODE as usize
                || w.0 == IMN_SETSENTENCEMODE as usize =>
        {
            write_local(|s| s.ime_activity = s.ime_activity.wrapping_add(1));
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
                caret: [left, top, _, bottom],
                document: [l, t, r, b],
            }) = placement
        {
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
