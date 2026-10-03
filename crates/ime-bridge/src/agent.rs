//! Apartment-thread TSF service. Network waits never run on an APP's UI thread.
use crate::{
    CLSID, PROFILE,
    bridge::message,
    ipc::{Command, Mapping, wide},
    model::*,
};
use std::{
    cell::{Cell, RefCell},
    mem::ManuallyDrop,
    rc::{Rc, Weak},
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, Threading::*},
        UI::{
            Input::KeyboardAndMouse::*,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            TextServices::*,
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, implement},
};
type WinResult<T> = windows::core::Result<T>;
static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);
pub(crate) struct Count;
impl Count {
    pub(crate) fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for Count {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::Release);
    }
}
thread_local! {static ACTIVE:RefCell<Option<Weak<State>>>=const{RefCell::new(None)};static OWNER:RefCell<Option<Owner>>=const{RefCell::new(None)};}
thread_local! { static EPOCH: Cell<u64> = const { Cell::new(0) }; }
fn next_epoch() -> u64 {
    EPOCH.with(|epoch| {
        let next = epoch
            .get()
            .checked_add(1)
            .expect("TSF context epoch exhausted");
        epoch.set(next);
        next
    })
}
const SUBCLASS: usize = 0x4152494d;
struct Owner {
    pid: u32,
    root: HWND,
    previous: TF_INPUTPROCESSORPROFILE,
    notice: HANDLE,
    process: HANDLE,
    gone: HANDLE,
    stop: HANDLE,
    worker: Option<std::thread::JoinHandle<()>>,
    _count: Count,
}
fn owner_message() -> u32 {
    unsafe { RegisterWindowMessageW(windows::core::w!("AnyRemote.Ime.OwnerGone.v1")) }
}
unsafe extern "system" fn owner_subclass(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = restore();
        } else if msg == owner_message() {
            let dead = OWNER.with(|o| {
                o.borrow().as_ref().is_some_and(|o| {
                    o.root == hwnd
                        && (WaitForSingleObject(o.process, 0) == WAIT_OBJECT_0
                            || WaitForSingleObject(o.gone, 0) == WAIT_OBJECT_0)
                })
            });
            if dead {
                if let Ok(s) = active() {
                    if cleanup(s, true, None).is_err() {
                        let _ = restore();
                    }
                } else {
                    let _ = restore();
                }
            }
            return LRESULT(0);
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveWindowSubclass(self.root, Some(owner_subclass), SUBCLASS);
            let _ = SetEvent(self.stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        unsafe {
            let _ = CloseHandle(self.notice);
            let _ = CloseHandle(self.process);
            let _ = CloseHandle(self.gone);
            let _ = CloseHandle(self.stop);
        }
    }
}
struct ActiveComposition {
    context: ITfContext,
    dirty: Cell<bool>,
    object: ITfComposition,
    original: Vec<u16>,
    expected: Vec<u16>,
    style: TF_SELECTIONSTYLE,
}
struct State {
    manager: ITfThreadMgr,
    client: u32,
    context: RefCell<Option<ITfContext>>,
    epoch: Cell<u64>,
    revision: Cell<u64>,
    transaction: RefCell<Transactions>,
    composition: RefCell<Option<ActiveComposition>>,
    manager_cookie: Cell<u32>,
    context_cookies: RefCell<Vec<u32>>,
    alive: Cell<bool>,
    editing: Cell<bool>,
}
fn notify() {
    OWNER.with(|o| {
        if let Some(o) = o.borrow().as_ref() {
            unsafe {
                let _ = SetEvent(o.notice);
            }
        }
    });
}
fn failure(s: impl Into<String>) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, s.into())
}
fn active() -> WinResult<Rc<State>> {
    ACTIVE
        .with(|s| s.borrow().as_ref().and_then(Weak::upgrade))
        .ok_or_else(|| failure("input proxy is not active"))
}
fn focused(manager: &ITfThreadMgr) -> WinResult<Option<ITfContext>> {
    unsafe {
        let mut doc: Option<ITfDocumentMgr> = None;
        (manager.vtable().GetFocus)(
            manager.as_raw(),
            (&mut doc as *mut Option<ITfDocumentMgr>).cast(),
        )
        .ok()?;
        let Some(doc) = doc else { return Ok(None) };
        let mut ctx: Option<ITfContext> = None;
        (doc.vtable().GetTop)(doc.as_raw(), (&mut ctx as *mut Option<ITfContext>).cast()).ok()?;
        Ok(ctx)
    }
}
impl State {
    fn bind(self: &Rc<Self>) -> WinResult<Option<ITfContext>> {
        let next = focused(&self.manager)?;
        let equal = self.context.borrow().as_ref().map(Interface::as_raw)
            == next.as_ref().map(Interface::as_raw);
        if !equal {
            self.unbind();
            self.epoch.set(next_epoch());
            self.revision.set(0);
            *self.context.borrow_mut() = next.clone();
            if let Some(ctx) = &next {
                unsafe {
                    let source: ITfSource = ctx.cast()?;
                    let sink: IUnknown = ContextSink {
                        state: Rc::downgrade(self),
                        _count: Count::new(),
                    }
                    .into();
                    for iid in [ITfTextEditSink::IID, ITfTextLayoutSink::IID] {
                        if let Ok(cookie) = source.AdviseSink(&iid, &sink) {
                            self.context_cookies.borrow_mut().push(cookie);
                        }
                    }
                }
            }
            notify();
            if self.composition.borrow().is_some() {
                let _ = cleanup(self.clone(), false, None);
            }
        }
        Ok(next)
    }
    fn unbind(&self) {
        let old = self.context.borrow_mut().take();
        let cookies = std::mem::take(&mut *self.context_cookies.borrow_mut());
        if let Some(ctx) = old {
            unsafe {
                if let Ok(source) = ctx.cast::<ITfSource>() {
                    for cookie in cookies {
                        let _ = source.UnadviseSink(cookie);
                    }
                }
            }
        }
    }
    fn deactivate(&self) {
        self.alive.set(false);
        self.unbind();
        unsafe {
            if let Ok(source) = self.manager.cast::<ITfSource>() {
                let _ = source.UnadviseSink(self.manager_cookie.get());
            }
        }
        self.composition.borrow_mut().take();
        self.transaction.borrow_mut().end("profile_deactivated");
        notify();
    }
    fn base(&self) -> Context {
        Context {
            epoch: self.epoch.get(),
            revision: self.revision.get(),
            composition: self.transaction.borrow().active.map(|v| v.0),
            terminal: self.transaction.borrow().terminal.clone(),
            ..Default::default()
        }
    }
}
#[implement(ITfTextInputProcessorEx, ITfDisplayAttributeProvider)]
struct Tip {
    state: RefCell<Option<Rc<State>>>,
    _count: Count,
}
impl ITfTextInputProcessor_Impl for Tip_Impl {
    fn Activate(&self, manager: Ref<ITfThreadMgr>, client: u32) -> WinResult<()> {
        let manager = manager.as_ref().ok_or(E_POINTER)?.clone();
        let state = Rc::new(State {
            manager,
            client,
            context: RefCell::new(None),
            epoch: Cell::new(next_epoch()),
            revision: Cell::new(0),
            transaction: RefCell::new(Transactions::default()),
            composition: RefCell::new(None),
            manager_cookie: Cell::new(0),
            context_cookies: RefCell::new(Vec::new()),
            alive: Cell::new(true),
            editing: Cell::new(false),
        });
        unsafe {
            let sink: IUnknown = ManagerSink {
                state: Rc::downgrade(&state),
                _count: Count::new(),
            }
            .into();
            let source: ITfSource = state.manager.cast()?;
            state
                .manager_cookie
                .set(source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink)?);
        }
        ACTIVE.with(|a| *a.borrow_mut() = Some(Rc::downgrade(&state)));
        *self.state.borrow_mut() = Some(state.clone());
        state.bind()?;
        Ok(())
    }
    fn Deactivate(&self) -> WinResult<()> {
        if let Some(state) = self.state.borrow_mut().take() {
            state.deactivate();
        }
        ACTIVE.with(|a| a.borrow_mut().take());
        Ok(())
    }
}
impl ITfTextInputProcessorEx_Impl for Tip_Impl {
    fn ActivateEx(&self, m: Ref<ITfThreadMgr>, id: u32, _flags: u32) -> WinResult<()> {
        self.Activate(m, id)
    }
}
#[implement(ITfThreadMgrEventSink)]
struct ManagerSink {
    state: Weak<State>,
    _count: Count,
}
impl ManagerSink {
    fn changed(&self) {
        if let Some(s) = self.state.upgrade() {
            let _ = s.bind();
        }
    }
}
impl ITfThreadMgrEventSink_Impl for ManagerSink_Impl {
    fn OnInitDocumentMgr(&self, _d: Ref<ITfDocumentMgr>) -> WinResult<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _d: Ref<ITfDocumentMgr>) -> WinResult<()> {
        self.changed();
        Ok(())
    }
    fn OnSetFocus(&self, _a: Ref<ITfDocumentMgr>, _b: Ref<ITfDocumentMgr>) -> WinResult<()> {
        self.changed();
        Ok(())
    }
    fn OnPushContext(&self, _c: Ref<ITfContext>) -> WinResult<()> {
        self.changed();
        Ok(())
    }
    fn OnPopContext(&self, _c: Ref<ITfContext>) -> WinResult<()> {
        self.changed();
        Ok(())
    }
}
#[implement(ITfTextEditSink, ITfTextLayoutSink)]
struct ContextSink {
    state: Weak<State>,
    _count: Count,
}
impl ITfTextEditSink_Impl for ContextSink_Impl {
    fn OnEndEdit(
        &self,
        _ctx: Ref<ITfContext>,
        _cookie: u32,
        record: Ref<ITfEditRecord>,
    ) -> WinResult<()> {
        if let Some(s) = self.state.upgrade() {
            unsafe {
                let Some(record) = record.as_ref() else {
                    return Ok(());
                };
                let selection = record.GetSelectionStatus()?.as_bool();
                let ranges = record.GetTextAndPropertyUpdates(TF_GTP_INCL_TEXT, &[])?;
                let mut changed = [None];
                let mut fetched = 0;
                let _ = ranges.Next(&mut changed, &mut fetched);
                let own = s.editing.replace(false);
                if fetched > 0
                    && !own
                    && let Some(c) = s.composition.borrow().as_ref()
                {
                    c.dirty.set(true);
                }
                if selection || fetched > 0 {
                    s.revision.set(s.revision.get().wrapping_add(1));
                    notify();
                }
            }
        }
        Ok(())
    }
}
impl ITfTextLayoutSink_Impl for ContextSink_Impl {
    fn OnLayoutChange(
        &self,
        _c: Ref<ITfContext>,
        _code: TfLayoutCode,
        _v: Ref<ITfContextView>,
    ) -> WinResult<()> {
        notify();
        Ok(())
    }
}
#[implement(ITfCompositionSink)]
struct CompositionSink {
    state: Weak<State>,
    _count: Count,
}
impl ITfCompositionSink_Impl for CompositionSink_Impl {
    fn OnCompositionTerminated(&self, _cookie: u32, _c: Ref<ITfComposition>) -> WinResult<()> {
        if let Some(s) = self.state.upgrade() {
            s.composition.borrow_mut().take();
            s.transaction.borrow_mut().end("app_ended");
            notify();
        }
        Ok(())
    }
}
unsafe fn selection(ctx: &ITfContext, cookie: u32) -> WinResult<(ITfRange, TF_SELECTIONSTYLE)> {
    unsafe {
        let mut sel = [TF_SELECTION::default()];
        let mut fetched = 0;
        let r = ctx.GetSelection(cookie, TF_DEFAULT_SELECTION, &mut sel, &mut fetched);
        let range = ManuallyDrop::take(&mut sel[0].range);
        r?;
        Ok((
            range
                .filter(|_| fetched == 1)
                .ok_or_else(|| failure("no editable selection"))?,
            sel[0].style,
        ))
    }
}
unsafe fn read_text(range: &ITfRange, cookie: u32) -> WinResult<Vec<u16>> {
    unsafe {
        let mut text = vec![0; MAX_TEXT + 1];
        let mut len = 0;
        range.GetText(cookie, 0, &mut text, &mut len)?;
        if len as usize > MAX_TEXT {
            return Err(failure("selection exceeds IME transaction limit"));
        }
        text.truncate(len as usize);
        validate_text(&text).map_err(|e| failure(e.to_string()))?;
        Ok(text)
    }
}
unsafe fn set_selection(
    ctx: &ITfContext,
    range: &ITfRange,
    cookie: u32,
    style: TF_SELECTIONSTYLE,
) -> WinResult<()> {
    unsafe {
        let mut selected = [TF_SELECTION {
            range: ManuallyDrop::new(Some(range.clone())),
            style,
        }];
        let result = ctx.SetSelection(cookie, &selected);
        drop(ManuallyDrop::take(&mut selected[0].range));
        result
    }
}
unsafe fn describe(state: &State, ctx: &ITfContext, cookie: u32) -> WinResult<Context> {
    unsafe {
        let mut c = state.base();
        let status = ctx.GetStatus()?;
        c.read_only = status.dwDynamicFlags & TS_SD_READONLY != 0;
        c.transitory = status.dwStaticFlags & TF_SS_TRANSITORY != 0;
        let (range, style) = selection(ctx, cookie)?;
        let view = ctx.GetActiveView()?;
        let hwnd = view.GetWnd()?;
        c.hwnd = hwnd.0 as u64;
        let focus = GetFocus();
        let control = native_control(focus);
        c.sensitive = control.sensitive;
        c.read_only |= control.read_only;
        // Input scope is optional. Never serialize surrounding text for a protected control.
        if let Ok(prop) = ctx.GetAppProperty(&GUID_PROP_INPUTSCOPE)
            && let Ok(mut value) = prop.GetValue(cookie, &range)
        {
            use windows::Win32::System::Variant::*;
            if value.Anonymous.Anonymous.vt == VT_UNKNOWN
                && let Some(unknown) = value.Anonymous.Anonymous.Anonymous.punkVal.as_ref()
                && let Ok(scope) = unknown.cast::<ITfInputScope>()
            {
                let mut scopes = std::ptr::null_mut();
                let mut count = 0;
                if scope.GetInputScopes(&mut scopes, &mut count).is_ok() && !scopes.is_null() {
                    if count <= 128 {
                        c.input_scopes = std::slice::from_raw_parts(scopes, count as usize)
                            .iter()
                            .map(|s| s.0)
                            .collect();
                        c.sensitive |= c
                            .input_scopes
                            .iter()
                            .any(|s| matches!(*s, 31 | 61 | 63..=66));
                    }
                    CoTaskMemFree(Some(scopes.cast()));
                }
            }
            let _ = VariantClear(&mut value);
        }
        let allowed = OWNER.with(|o| {
            o.borrow().as_ref().is_some_and(|o| {
                let root = GetAncestor(hwnd, GA_ROOT);
                root == o.root || GetAncestor(root, GA_ROOTOWNER) == o.root
            })
        });
        c.supported = allowed && !c.read_only && !c.sensitive && !control.legacy;
        c.detail = if c.sensitive {
            "protected input"
        } else if c.read_only {
            "read-only context"
        } else if !allowed {
            "focus is outside the remote application"
        } else if control.legacy {
            "IMM compatibility control: local composition fallback"
        } else {
            "TSF native composition"
        }
        .into();
        if !c.sensitive {
            if let Ok(acp) = range.cast::<ITfRangeACP>() {
                let mut start = 0;
                let mut len = 0;
                if acp.GetExtent(&mut start, &mut len).is_ok() {
                    c.selection = Some([start, len]);
                }
            }
            let caret = range.Clone()?;
            caret.Collapse(
                cookie,
                if style.ase == TF_AE_START {
                    TF_ANCHOR_START
                } else {
                    TF_ANCHOR_END
                },
            )?;
            let mut rect = RECT::default();
            let mut clipped = windows::core::BOOL(0);
            if view
                .GetTextExt(cookie, &caret, &mut rect, &mut clipped)
                .is_ok()
            {
                c.caret = Some([rect.left, rect.top, rect.right, rect.bottom]);
                c.clipped = clipped.as_bool();
            }
        }
        if c.supported && state.composition.borrow().is_none() && !range.IsEmpty(cookie)?.as_bool()
        {
            // TSF can replace text but cannot round-trip arbitrary APP formatting.
            // Preserve a selected rich range until the client commits via the APP's
            // normal text-input path. Native composition remains safe at a caret.
            c.supported = false;
            c.detail = "selected text: local composition preserves document formatting".into();
        }
        if c.supported {
            // These reads stay within this granted edit session. The client answers
            // synchronous IME queries from the delivered cache, never from the network.
            c.surrounding = surrounding(state, &range, cookie).ok();
        }
        Ok(c)
    }
}
unsafe fn extent(range: &ITfRange) -> WinResult<[i32; 2]> {
    unsafe {
        let acp: ITfRangeACP = range.cast()?;
        let mut start = 0;
        let mut length = 0;
        acp.GetExtent(&mut start, &mut length)?;
        Ok([start, length])
    }
}
unsafe fn surrounding(state: &State, selection: &ITfRange, cookie: u32) -> WinResult<Surrounding> {
    unsafe {
        let [selected, length] = extent(selection)?;
        if length < 0 || length as usize > MAX_TEXT / 2 {
            return Err(failure("selection too large for context cache"));
        }
        let range = selection.Clone()?;
        let mut shifted = 0;
        range.ShiftStart(cookie, -1024, &mut shifted, std::ptr::null())?;
        range.ShiftEnd(cookie, 1024, &mut shifted, std::ptr::null())?;
        let [mut start, _] = extent(&range)?;
        let mut text = vec![0u16; MAX_TEXT];
        let mut count = 0;
        range.GetText(cookie, 0, &mut text, &mut count)?;
        text.truncate(count as usize);
        if text.first().is_some_and(|v| (0xdc00..=0xdfff).contains(v)) {
            text.remove(0);
            start += 1;
        }
        if text.last().is_some_and(|v| (0xd800..=0xdbff).contains(v)) {
            text.pop();
        }
        let active = state
            .composition
            .borrow()
            .as_ref()
            .map(|c| c.object.clone());
        let composition = active
            .and_then(|object| object.GetRange().ok())
            .and_then(|r| extent(&r).ok())
            .map(|[s, n]| [(s - start) as u32, n as u32]);
        let result = Surrounding {
            text,
            selection: [(selected - start) as u32, length as u32],
            composition,
        };
        result.validate().map_err(|e| failure(e.to_string()))?;
        Ok(result)
    }
}
unsafe fn apply(state: &Rc<State>, ctx: &ITfContext, cookie: u32, op: &Operation) -> WinResult<()> {
    unsafe {
        op.validate().map_err(|e| failure(e.to_string()))?;
        let context = describe(state, ctx, cookie)?;
        if matches!(op, Operation::Snapshot) {
            return Ok(());
        }
        if !context.supported {
            return Err(failure(context.detail));
        }
        match op {
            Operation::Snapshot => {}
            Operation::Abort { composition } => {
                if state
                    .transaction
                    .borrow()
                    .active
                    .is_some_and(|a| a.0 == *composition)
                {
                    cancel(state, ctx, cookie)?;
                }
            }
            Operation::Begin {
                context: epoch,
                composition,
            } => {
                if *epoch != state.epoch.get() {
                    return Err(failure("text context changed before composition began"));
                }
                if state.transaction.borrow().active.is_some()
                    || *composition <= state.transaction.borrow().highest
                {
                    return Err(failure("stale or overlapping composition"));
                }
                let (range, style) = selection(ctx, cookie)?;
                let original = read_text(&range, cookie)?;
                let compositions: ITfContextComposition = ctx.cast()?;
                let sink: ITfCompositionSink = CompositionSink {
                    state: Rc::downgrade(state),
                    _count: Count::new(),
                }
                .into();
                let object = compositions.StartComposition(cookie, &range, &sink)?;
                state
                    .transaction
                    .borrow_mut()
                    .begin(*composition)
                    .map_err(|e| failure(e.to_string()))?;
                *state.composition.borrow_mut() = Some(ActiveComposition {
                    context: ctx.clone(),
                    dirty: Cell::new(false),
                    object,
                    expected: original.clone(),
                    original,
                    style,
                });
            }
            Operation::Update {
                composition,
                serial,
                preedit,
            } => {
                state
                    .transaction
                    .borrow()
                    .check(*composition, *serial)
                    .map_err(|e| failure(e.to_string()))?;
                let object = state
                    .composition
                    .borrow()
                    .as_ref()
                    .ok_or_else(|| failure("composition ended"))?
                    .object
                    .clone();
                let range = object.GetRange()?;
                let preedit = preedit
                    .for_document(text_store_newlines(&preedit.text))
                    .map_err(|e| failure(e.to_string()))?;
                range.SetText(cookie, 0, &preedit.text)?;
                let actual = read_text(&range, cookie)?;
                if let Some(active) = state.composition.borrow_mut().as_mut() {
                    active.expected = actual.clone();
                }
                let preedit = preedit
                    .for_document(actual)
                    .map_err(|e| failure(e.to_string()))?;
                crate::attributes::apply(ctx, &range, cookie, &preedit.attributes)?;
                let caret = range.Clone()?;
                caret.Collapse(cookie, TF_ANCHOR_START)?;
                let mut shifted = 0;
                caret.ShiftEnd(
                    cookie,
                    preedit.cursor as i32,
                    &mut shifted,
                    std::ptr::null(),
                )?;
                if shifted != preedit.cursor as i32 {
                    return Err(failure("APP truncated composition"));
                }
                caret.Collapse(cookie, TF_ANCHOR_END)?;
                set_selection(
                    ctx,
                    &caret,
                    cookie,
                    TF_SELECTIONSTYLE {
                        ase: TF_AE_END,
                        fInterimChar: false.into(),
                    },
                )?;
                state
                    .transaction
                    .borrow_mut()
                    .applied(*composition, *serial);
            }
            Operation::Commit {
                composition,
                serial,
                text,
            } => {
                state
                    .transaction
                    .borrow()
                    .check(*composition, *serial)
                    .map_err(|e| failure(e.to_string()))?;
                let object = state
                    .composition
                    .borrow()
                    .as_ref()
                    .ok_or_else(|| failure("composition ended"))?
                    .object
                    .clone();
                let range = object.GetRange()?;
                ctx.GetProperty(&GUID_PROP_ATTRIBUTE)?
                    .Clear(cookie, &range)?;
                range.SetText(cookie, 0, &text_store_newlines(text))?;
                if let Some(active) = state.composition.borrow_mut().as_mut() {
                    active.expected = read_text(&range, cookie)?;
                }
                let caret = range.Clone()?;
                caret.Collapse(cookie, TF_ANCHOR_END)?;
                set_selection(
                    ctx,
                    &caret,
                    cookie,
                    TF_SELECTIONSTYLE {
                        ase: TF_AE_END,
                        fInterimChar: false.into(),
                    },
                )?;
                object.EndComposition(cookie)?;
                state.composition.borrow_mut().take();
                state.transaction.borrow_mut().end("committed");
            }
            Operation::Cancel {
                composition,
                serial,
            } => {
                state
                    .transaction
                    .borrow()
                    .check(*composition, *serial)
                    .map_err(|e| failure(e.to_string()))?;
                cancel(state, ctx, cookie)?;
            }
        }
        Ok(())
    }
}
unsafe fn cancel(state: &State, ctx: &ITfContext, cookie: u32) -> WinResult<()> {
    unsafe {
        let saved = state.composition.borrow().as_ref().map(|v| {
            (
                v.object.clone(),
                v.original.clone(),
                v.expected.clone(),
                v.style,
                v.dirty.get(),
            )
        });
        if let Some((object, text, expected, style, dirty)) = saved {
            let range = object.GetRange()?;
            let dirty =
                dirty || !read_text(&range, cookie).is_ok_and(|current| current == expected);
            ctx.GetProperty(&GUID_PROP_ATTRIBUTE)?
                .Clear(cookie, &range)?;
            if !dirty {
                range.SetText(cookie, 0, &text)?;
                set_selection(ctx, &range, cookie, style)?;
            }
            object.EndComposition(cookie)?;
            state.composition.borrow_mut().take();
            state.transaction.borrow_mut().end(if dirty {
                "external_edit_preserved"
            } else {
                "cancelled"
            });
        }
        Ok(())
    }
}
fn restore() -> WinResult<()> {
    let previous = OWNER.with(|o| o.borrow().as_ref().map(|o| o.previous));
    if let Some(p) = previous {
        unsafe {
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let languages: ITfInputProcessorProfiles = profiles.cast()?;
            languages.ChangeCurrentLanguage(p.langid)?;
            profiles.ActivateProfile(
                p.dwProfileType,
                p.langid,
                &p.clsid,
                &p.guidProfile,
                p.hkl,
                0,
            )?;
        }
    }
    let owner = OWNER.with(|o| o.borrow_mut().take());
    drop(owner);
    Ok(())
}
#[implement(ITfEditSession)]
struct Edit {
    state: Rc<State>,
    context: ITfContext,
    epoch: u64,
    op: Option<Operation>,
    detach: bool,
    mapping: Option<Mapping>,
    _count: Count,
}
impl ITfEditSession_Impl for Edit_Impl {
    fn DoEditSession(&self, cookie: u32) -> WinResult<()> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            if self.mapping.as_ref().is_some_and(Mapping::cancelled) {
                return Err(failure("request cancelled before edit grant"));
            }
            if !self.state.alive.get()
                || (self.op.is_some() && self.epoch != self.state.epoch.get())
            {
                return Err(failure("focus context expired before edit grant"));
            }
            self.state
                .editing
                .set(!matches!(self.op, Some(Operation::Snapshot)));
            let result = if let Some(op) = &self.op {
                apply(&self.state, &self.context, cookie, op)
            } else {
                cancel(&self.state, &self.context, cookie)
            };
            let snapshot =
                describe(&self.state, &self.context, cookie).unwrap_or_else(|_| self.state.base());
            if self.detach {
                restore()?;
            }
            Ok(Reply {
                accepted: result.is_ok(),
                detail: result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "applied".into()),
                context: snapshot,
            })
        }))
        .unwrap_or_else(|_| Err(failure("IME edit panicked")));
        let reply = result.unwrap_or_else(|e| Reply {
            accepted: false,
            detail: e.to_string(),
            context: self.state.base(),
        });
        if let Some(mapping) = &self.mapping {
            let _ = mapping.write(&reply);
        }
        if !matches!(self.op, Some(Operation::Snapshot)) {
            notify();
        }
        Ok(())
    }
}
fn cleanup(state: Rc<State>, detach: bool, mapping: Option<Mapping>) -> anyhow::Result<()> {
    let context = state
        .composition
        .borrow()
        .as_ref()
        .map(|c| c.context.clone());
    if let Some(context) = context {
        let session: ITfEditSession = Edit {
            epoch: state.epoch.get(),
            state: state.clone(),
            context: context.clone(),
            op: None,
            detach,
            mapping,
            _count: Count::new(),
        }
        .into();
        unsafe {
            context
                .RequestEditSession(state.client, &session, TF_ES_ASYNC | TF_ES_READWRITE)?
                .ok()?;
        }
    } else {
        if detach {
            restore()?;
        }
        if let Some(mapping) = mapping {
            mapping.write(&Reply {
                accepted: true,
                detail: "detached".into(),
                context: state.base(),
            })?;
        }
    }
    Ok(())
}
fn request(mapping: Mapping, op: Option<Operation>) -> anyhow::Result<()> {
    anyhow::ensure!(!mapping.cancelled(), "IME request already cancelled");
    if active().is_err() {
        if op.is_none() {
            restore()?;
            mapping.write(&Reply {
                accepted: true,
                detail: "detached inactive proxy".into(),
                context: Context::default(),
            })?;
            return Ok(());
        }
        if matches!(op, Some(Operation::Snapshot)) {
            // Windows may deactivate a thread's TIP when focus or the session's
            // input profile changes. Reacquire only while this connection owns
            // a live lease, without replaying any old editing operation.
            activate_owned_proxy()?;
        }
    }
    let state = active()?;
    if let Some(Operation::Abort { composition }) = op.as_ref() {
        if state
            .transaction
            .borrow()
            .active
            .is_some_and(|a| a.0 == *composition)
        {
            return cleanup(state, false, Some(mapping));
        }
        mapping.write(&Reply {
            accepted: true,
            detail: "composition already ended".into(),
            context: state.base(),
        })?;
        return Ok(());
    }
    if op.is_none() {
        return cleanup(state, true, Some(mapping));
    }
    let Some(context) = state.bind()? else {
        mapping.write(&Reply {
            accepted: matches!(op, Some(Operation::Snapshot)),
            detail: "no TSF edit context".into(),
            context: state.base(),
        })?;
        return Ok(());
    };
    if let Some(context) = blocked_context(&state, &context)? {
        mapping.write(&Reply {
            accepted: matches!(op, Some(Operation::Snapshot)),
            detail: context.detail.clone(),
            context,
        })?;
        return Ok(());
    }
    let epoch = state.epoch.get();
    let read = matches!(op, Some(Operation::Snapshot));
    let session: ITfEditSession = Edit {
        state: state.clone(),
        context: context.clone(),
        epoch,
        op,
        detach: false,
        mapping: Some(mapping),
        _count: Count::new(),
    }
    .into();
    unsafe {
        context
            .RequestEditSession(
                state.client,
                &session,
                TF_ES_ASYNC | if read { TF_ES_READ } else { TF_ES_READWRITE },
            )?
            .ok()?;
    }
    Ok(())
}
fn blocked_context(state: &State, context: &ITfContext) -> WinResult<Option<Context>> {
    unsafe {
        let mut result = state.base();
        let control = native_control(GetFocus());
        result.read_only = control.read_only;
        result.sensitive = control.sensitive;
        if result.read_only || result.sensitive || control.legacy {
            result.detail = if result.sensitive {
                "protected input"
            } else if result.read_only {
                "read-only control"
            } else {
                "IMM compatibility control: local composition fallback"
            }
            .into();
            result.hwnd = GetFocus().0 as u64;
            return Ok(Some(result));
        }
        let status = context.GetStatus()?;
        result.read_only = status.dwDynamicFlags & TS_SD_READONLY != 0;
        result.transitory = status.dwStaticFlags & TF_SS_TRANSITORY != 0;
        let mut disabled = false;
        if let Ok(compartments) = context.cast::<ITfCompartmentMgr>() {
            for id in [
                GUID_COMPARTMENT_KEYBOARD_DISABLED,
                GUID_COMPARTMENT_EMPTYCONTEXT,
            ] {
                if let Ok(c) = compartments.GetCompartment(&id)
                    && let Ok(mut value) = c.GetValue()
                {
                    use windows::Win32::System::Variant::*;
                    if value.Anonymous.Anonymous.vt == VT_I4 {
                        disabled |= value.Anonymous.Anonymous.Anonymous.lVal != 0;
                    }
                    let _ = VariantClear(&mut value);
                }
            }
        }
        if result.read_only || disabled {
            result.detail = if result.read_only {
                "read-only context"
            } else {
                "TSF input disabled or empty"
            }
            .into();
            result.hwnd = context
                .GetActiveView()
                .and_then(|v| v.GetWnd())
                .map(|h| h.0 as u64)
                .unwrap_or(0);
            return Ok(Some(result));
        }
        Ok(None)
    }
}
#[derive(Default)]
struct NativeControl {
    read_only: bool,
    sensitive: bool,
    legacy: bool,
}
// Win32 EDIT's IMM-to-TSF bridge does not expose the original selection text.
// RichEdit exposes a complete store only when the application enables SES_USECTF.
// Never change an application's editing mode to manufacture that capability.
unsafe fn native_control(hwnd: HWND) -> NativeControl {
    unsafe {
        let mut name = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut name);
        let name = String::from_utf16_lossy(&name[..n.max(0) as usize]).to_ascii_lowercase();
        let rich = name.starts_with("richedit");
        if name != "edit" && !rich {
            return NativeControl::default();
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        NativeControl {
            sensitive: style & ES_PASSWORD as u32 != 0,
            read_only: style & ES_READONLY as u32 != 0,
            legacy: !rich || SendMessageW(hwnd, 1229, None, None).0 & 0x10000 == 0,
        }
    }
}
fn attach(hwnd: HWND, owner: u32, notice: &str) -> anyhow::Result<Context> {
    unsafe {
        anyhow::ensure!(
            OWNER.with(|o| o.borrow().is_none()),
            "another IME controller is attached"
        );
        anyhow::ensure!(
            notice.starts_with(&format!("Local\\AnyRemote.Ime.{owner}."))
                && notice.ends_with(".notice"),
            "unexpected IME event namespace"
        );
        let event = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide(notice).as_ptr()))?;
        let mut event_transferred = false;
        let result = (|| -> anyhow::Result<Context> {
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let mut previous = TF_INPUTPROCESSORPROFILE::default();
            profiles.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut previous)?;
            // Windows can keep this profile selected after a session transition
            // or select it before a controller attaches. Profile selection is
            // not an ownership lease. Reuse an idle service and restore that
            // same selection on detach, while refusing any unowned composition.
            if previous.clsid == CLSID {
                anyhow::ensure!(
                    active().map_or(true, |state| state.composition.borrow().is_none()),
                    "selected proxy still has an unowned composition"
                );
            }
            let process = OpenProcess(PROCESS_SYNCHRONIZE, false, owner)?;
            let gone = match OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE,
                false,
                PCWSTR(wide(&notice.replace(".notice", ".gone")).as_ptr()),
            ) {
                Ok(h) => h,
                Err(error) => {
                    let _ = CloseHandle(process);
                    return Err(error.into());
                }
            };
            let stop = match CreateEventW(None, true, false, None) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(process);
                    let _ = CloseHandle(gone);
                    return Err(e.into());
                }
            };
            let root = GetAncestor(hwnd, GA_ROOT);
            event_transferred = true;
            let mut lease = Owner {
                pid: owner,
                root,
                previous,
                notice: event,
                process,
                gone,
                stop,
                worker: None,
                _count: Count::new(),
            };
            anyhow::ensure!(
                SetWindowSubclass(root, Some(owner_subclass), SUBCLASS, 0).as_bool(),
                "attach IME owner cleanup"
            );
            let handles = [stop.0 as usize, process.0 as usize, gone.0 as usize];
            let target = root.0 as usize;
            lease.worker = Some(
                std::thread::Builder::new()
                    .name("ime-owner-exit".into())
                    .spawn(move || {
                        let handles = handles.map(|v| HANDLE(v as *mut _));
                        let result = WaitForMultipleObjects(&handles, false, INFINITE);
                        if result == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
                            || result == WAIT_EVENT(WAIT_OBJECT_0.0 + 2)
                        {
                            let _ = PostMessageW(
                                Some(HWND(target as *mut _)),
                                owner_message(),
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    })?,
            );
            OWNER.with(|o| *o.borrow_mut() = Some(lease));
            activate_owned_proxy()?;
            let s = active()?;
            // A selected TIP can outlive its connection. The next connection
            // has its own transaction IDs; retire the old context and counters
            // even when Windows reuses this service object without Activate.
            s.epoch.set(next_epoch());
            s.revision.set(0);
            *s.transaction.borrow_mut() = Transactions::default();
            Ok(s.base())
        })();
        if result.is_err() {
            if OWNER.with(|o| o.borrow().is_some()) {
                let _ = restore();
            } else if !event_transferred {
                let _ = CloseHandle(event);
            }
        }
        result
    }
}
fn activate_owned_proxy() -> WinResult<()> {
    unsafe {
        let live = OWNER.with(|owner| {
            owner.borrow().as_ref().is_some_and(|owner| {
                WaitForSingleObject(owner.process, 0) == WAIT_TIMEOUT
                    && WaitForSingleObject(owner.gone, 0) == WAIT_TIMEOUT
            })
        });
        if !live {
            return Err(failure("IME connection lease ended"));
        }
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let enabled: ITfInputProcessorProfiles = profiles.cast()?;
        let language = enabled.GetCurrentLanguage()?;
        enabled.EnableLanguageProfile(&CLSID, language, &PROFILE, true)?;
        profiles.ActivateProfile(
            TF_PROFILETYPE_INPUTPROCESSOR,
            language,
            &CLSID,
            &PROFILE,
            HKL::default(),
            0,
        )?;
        Ok(())
    }
}
/// # Safety
/// Called by Windows on the explicitly selected application thread.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AnyRemoteImeHook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && lp.0 != 0 && std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB")
        {
            let c = &*(lp.0 as *const CWPSTRUCT);
            if c.message == message()
                && let Ok(mapping) =
                    Mapping::open(&Mapping::name(c.wParam.0 as u32, c.lParam.0 as u64))
            {
                let command = mapping.command(c.wParam.0 as u32);
                match command {
                    Ok(Command::Attach { notice }) => {
                        let r = if mapping.cancelled() {
                            Err(anyhow::anyhow!("attach request expired"))
                        } else {
                            attach(c.hwnd, c.wParam.0 as u32, &notice)
                        };
                        let _ = mapping.write(&match r {
                            Ok(context) => Reply {
                                accepted: true,
                                detail: "attached".into(),
                                context,
                            },
                            Err(e) => Reply {
                                accepted: false,
                                detail: e.to_string(),
                                context: Context::default(),
                            },
                        });
                    }
                    Ok(cmd) => {
                        let owned = OWNER.with(|o| {
                            o.borrow()
                                .as_ref()
                                .is_some_and(|o| o.pid == c.wParam.0 as u32)
                        });
                        if !owned {
                            let _ = mapping.write(&Reply {
                                accepted: false,
                                detail: "IME owner mismatch".into(),
                                context: Context::default(),
                            });
                        } else {
                            let op = match cmd {
                                Command::Invoke(op) => Some(op),
                                Command::Detach => None,
                                _ => unreachable!(),
                            };
                            // Keep a second view for immediate dispatch failures. Successful async
                            // sessions retain their own mapping until Windows grants the edit lock.
                            let backup =
                                Mapping::open(&Mapping::name(c.wParam.0 as u32, c.lParam.0 as u64));
                            if let Err(e) = request(mapping, op)
                                && let Ok(backup) = backup
                            {
                                let _ = backup.write(&Reply {
                                    accepted: false,
                                    detail: e.to_string(),
                                    context: Context::default(),
                                });
                            }
                        }
                    }
                    Err(e) => {
                        let _ = mapping.write(&Reply {
                            accepted: false,
                            detail: e.to_string(),
                            context: Context::default(),
                        });
                    }
                }
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
#[implement(IClassFactory)]
struct Factory {
    _count: Count,
}
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> WinResult<()> {
        unsafe {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            *out = std::ptr::null_mut();
            if iid.is_null() {
                return Err(E_POINTER.into());
            }
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let tip: IUnknown = Tip {
                state: RefCell::new(None),
                _count: Count::new(),
            }
            .into();
            tip.query(iid, out).ok()
        }
    }
    fn LockServer(&self, lock: windows::core::BOOL) -> WinResult<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, Ordering::Relaxed);
        } else {
            let _ = LOCKS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
        Ok(())
    }
}
/// # Safety
/// Standard COM export; non-null caller pointers must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    unsafe {
        if out.is_null() {
            return E_POINTER;
        }
        *out = std::ptr::null_mut();
        if clsid.is_null() || iid.is_null() {
            return E_POINTER;
        }
        if *clsid != CLSID {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IUnknown = Factory {
            _count: Count::new(),
        }
        .into();
        factory.query(iid, out)
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::Acquire) == 0 && LOCKS.load(Ordering::Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

impl ITfDisplayAttributeProvider_Impl for Tip_Impl {
    fn EnumDisplayAttributeInfo(&self) -> WinResult<IEnumTfDisplayAttributeInfo> {
        Ok(crate::attributes::enumerate())
    }
    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> WinResult<ITfDisplayAttributeInfo> {
        if guid.is_null() {
            return Err(E_POINTER.into());
        }
        let index = crate::attributes::GUIDS
            .iter()
            .position(|g| *g == unsafe { *guid })
            .ok_or(E_INVALIDARG)?;
        Ok(crate::attributes::info(index))
    }
}
