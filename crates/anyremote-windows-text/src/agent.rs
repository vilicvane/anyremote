//! Apartment-thread TSF service. Network waits never run on an APP's UI thread.
use crate::{
    CLSID, PROFILE,
    bridge::{decode_dispatch_mapping_name, message},
    fault::{classify, classify_any, error as domain, model as model_error},
    ipc::{Command, Mapping, wide},
};
use anyremote_text::*;
use std::{
    cell::{Cell, RefCell},
    mem::ManuallyDrop,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{ClientToScreen, LOGFONTW},
        System::{Com::*, LibraryLoader::GetModuleHandleW, Threading::*},
        UI::{
            HiDpi::{
                DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
                GetDpiForWindow, GetThreadDpiAwarenessContext,
                LogicalToPhysicalPointForPerMonitorDPI,
            },
            Input::{Ime::*, KeyboardAndMouse::*},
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
thread_local! { static RETIRED: RefCell<Option<(u32,[u64;2])>> = const { RefCell::new(None) }; }
static EPOCH: AtomicU64 = AtomicU64::new(0);
thread_local! { static ATTACHING: Rc<Cell<bool>> = Rc::default(); }
// A profile API can pump the apartment. Keep the transition owned independently
// of OWNER so no RefCell borrow crosses COM, including COM Release.
struct Transition(Rc<Cell<bool>>);
impl Transition {
    fn enter(flag: Rc<Cell<bool>>) -> WinResult<Self> {
        if flag.replace(true) {
            return Err(domain(
                FailureKind::CleanupPending,
                "text profile transition in progress",
            ));
        }
        Ok(Self(flag))
    }
}
impl Drop for Transition {
    fn drop(&mut self) {
        self.0.set(false);
    }
}
fn next_epoch() -> u64 {
    // Process-wide monotonic epochs ensure rebinding across UI threads inside
    // one multi-threaded APP (such as Win11 Notepad tabs or XAML chrome) never
    // regresses the context epoch observed by the remote client.
    let previous = EPOCH.fetch_add(1, Ordering::Relaxed);
    previous
        .checked_add(1)
        .expect("TSF context epoch exhausted")
}
const SUBCLASS: usize = 0x4152494d;
const CLEANUP_WAKE: u32 = WM_APP + 83;
struct Owner {
    pid: u32,
    root: HWND,
    subclassed: HWND,
    lease: [u64; 2],
    marker: Vec<u16>,
    marker_value: u64,
    state: Option<Rc<State>>,
    observer_mode: bool,
    observer_epoch: u64,
    observer_reason: Option<String>,
    observer_retries_left: u8,
    transition: Rc<Cell<bool>>,
    profile_touched: bool,
    cleanup: Option<Rc<DetachWork>>,
    previous: TF_INPUTPROCESSORPROFILE,
    notice: HANDLE,
    released: Rc<OwnedHandle>,
    process: HANDLE,
    gone: HANDLE,
    stop: HANDLE,
    worker: Option<std::thread::JoinHandle<()>>,
    dispatcher: CleanupWindow,
    _count: Count,
}
// This lease-owned window survives destruction of the application root. It
// dispatches cleanup after TSF returns the edit lock, without a timer or thread
// message that the application's own message pump could silently discard.
struct CleanupWindow {
    hwnd: HWND,
    class: Vec<u16>,
    instance: HINSTANCE,
}
impl CleanupWindow {
    fn new(lease: [u64; 2]) -> WinResult<Self> {
        // SAFETY: all USER objects are created and destroyed on this target UI
        // thread; the unique class and its procedure outlive the window.
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = wide(&format!(
                "AnyRemote.Text.Cleanup.{:016x}{:016x}",
                lease[0], lease[1]
            ));
            let definition = WNDCLASSW {
                hInstance: instance,
                lpszClassName: PCWSTR(class.as_ptr()),
                lpfnWndProc: Some(cleanup_procedure),
                ..Default::default()
            };
            if RegisterClassW(&definition) == 0 {
                return Err(windows::core::Error::from_thread());
            }
            let mut owned = Self {
                hwnd: HWND::default(),
                class,
                instance,
            };
            owned.hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                PCWSTR(owned.class.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )?;
            Ok(owned)
        }
    }
}
impl Drop for CleanupWindow {
    fn drop(&mut self) {
        // SAFETY: uniquely owned UI-thread objects; no borrowed class name or
        // callback survives this destruction and class unregister.
        unsafe {
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
            let _ = UnregisterClassW(PCWSTR(self.class.as_ptr()), Some(self.instance));
        }
    }
}
unsafe extern "system" fn cleanup_procedure(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    // Restoring can retire OWNER, including its module count, while this
    // procedure is still on the stack. Keep the DLL live through our return.
    let _count = Count::new();
    if msg == owner_message() || msg == CLEANUP_WAKE {
        let owned = OWNER.with(|owner| {
            owner
                .borrow()
                .as_ref()
                .is_some_and(|owner| owner.dispatcher.hwnd == hwnd)
        });
        if owned {
            if msg == CLEANUP_WAKE {
                drive_detach();
            } else {
                let _ = detach_owner(None);
            }
        }
        return LRESULT(0);
    }
    // SAFETY: preserve standard handling of this live message-only window.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum DetachStage {
    #[default]
    Queued,
    Editing,
    RestoreQueued,
    Restoring,
    Done,
}
#[derive(Default)]
struct DetachWork {
    waiters: RefCell<Vec<Mapping>>,
    stage: Cell<DetachStage>,
}
impl DetachWork {
    fn add(&self, mapping: Option<Mapping>) -> WinResult<()> {
        if let Some(mapping) = mapping {
            let mut waiters = self.waiters.borrow_mut();
            if waiters.len() >= 16 {
                return Err(domain(FailureKind::Busy, "too many native cleanup waiters"));
            }
            waiters.push(mapping);
        }
        Ok(())
    }
    fn complete(&self, reply: &Reply) {
        if self.stage.replace(DetachStage::Done) == DetachStage::Done {
            return;
        }
        let waiters = std::mem::take(&mut *self.waiters.borrow_mut());
        for mapping in waiters {
            let _ = mapping.write(reply);
        }
    }
}
fn owner_message() -> u32 {
    // SAFETY: The static UTF-16 namespace is NUL terminated and lives for the call.
    unsafe { RegisterWindowMessageW(windows::core::w!("AnyRemote.Text.OwnerGone.v1")) }
}
unsafe extern "system" fn owner_subclass(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: Windows invokes this subclass with its live HWND and original message arguments.
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = detach_owner(None);
            drive_detach();
        } else if msg == WM_KILLFOCUS || msg == WM_SETFOCUS {
            // Wake the host text session immediately so cross-thread focus
            // transfers and refocusing inside the same top-level window (e.g.,
            // Notepad tabs, WebView2 frames, or Find bar) refresh promptly.
            notify();
        } else if msg == WM_IME_NOTIFY
            && matches!(
                wp.0 as u32,
                IMN_SETCOMPOSITIONWINDOW | IMN_SETCANDIDATEPOS | IMN_SETCOMPOSITIONFONT
            )
        {
            // IMM32 / Qt5 / custom editors update caret placement via
            // ImmSetCompositionWindow/ImmSetCandidateWindow without moving HWND
            // focus or raising TSF layout sinks. Wake the host immediately.
            notify();
        } else if msg == owner_message() {
            let dead = OWNER.with(|o| {
                o.borrow().as_ref().is_some_and(|o| {
                    o.subclassed == hwnd
                        && (WaitForSingleObject(o.process, 0) == WAIT_OBJECT_0
                            || WaitForSingleObject(o.gone, 0) == WAIT_OBJECT_0)
                })
            });
            if dead {
                let _ = detach_owner(None);
            }
            drive_detach();
            return LRESULT(0);
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: The owner retains its subclass target and uniquely owns the stop event.
        unsafe {
            let _ = RemoveWindowSubclass(self.subclassed, Some(owner_subclass), SUBCLASS);
            let _ = SetEvent(self.stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // SAFETY: The watcher has exited, so these uniquely owned event/process handles have no remaining users.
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
    /// True once `Operation::Update` has actually mutated the composition range
    /// via `SetText`. Prevents a no-op `Begin -> Cancel` from writing an empty
    /// string into a CUAS transitory `EDIT` context and deleting a pre-selected
    /// filename (such as `IFileSaveDialog`'s default selection).
    wrote_preedit: Cell<bool>,
    object: ITfComposition,
    /// Original UTF-16 text replaced by the composition when it fits within
    /// `MAX_TEXT`; `None` for oversized selections (e.g. `Ctrl+A` on a large
    /// document) so `Begin` still succeeds and cancellation simply clears the
    /// active composition just like native Windows IMEs.
    original: Option<Vec<u16>>,
    expected: RefCell<Option<Vec<u16>>>,
    style: TF_SELECTIONSTYLE,
}
struct State {
    manager: ITfThreadMgr,
    client: u32,
    context: RefCell<Option<Rc<ITfContext>>>,
    epoch: Cell<u64>,
    revision: Cell<u64>,
    transaction: Rc<RefCell<Transactions>>,
    native_focus: Cell<HWND>,
    unicode_up: Cell<Option<u16>>,
    mutated: Cell<bool>,
    poisoned: Cell<bool>,
    composition: RefCell<Option<Rc<ActiveComposition>>>,
    manager_cookie: Cell<u32>,
    context_cookies: RefCell<Vec<u32>>,
    alive: Cell<bool>,
    editing: Cell<bool>,
    edit_depth: Cell<usize>,
}
struct EditCall<'a>(&'a State);
impl Drop for EditCall<'_> {
    fn drop(&mut self) {
        self.0.edit_depth.set(self.0.edit_depth.get() - 1);
        if self.0.edit_depth.get() == 0 {
            let pending = OWNER.with(|owner| {
                owner.borrow().as_ref().is_some_and(|owner| {
                    owner.cleanup.as_ref().is_some_and(|work| {
                        matches!(
                            work.stage.get(),
                            DetachStage::Queued | DetachStage::RestoreQueued
                        )
                    })
                })
            });
            if pending {
                wake_cleanup();
            }
        }
    }
}
fn notify() {
    OWNER.with(|o| {
        if let Some(o) = o.borrow().as_ref() {
            // SAFETY: OWNER retains the notification event on this UI thread.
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
        .filter(|state| state.alive.get())
        .ok_or_else(|| domain(FailureKind::Unavailable, "input proxy is not active"))
}
fn owner_valid(lease: [u64; 2], editing: bool) -> bool {
    owner_matches(lease, editing, false)
}
unsafe fn root_owns_focus(root: HWND) -> bool {
    // SAFETY: read-only focus/ancestor queries on live Win32 handles.
    unsafe {
        let local = GetFocus();
        if !local.0.is_null() {
            return local == root
                || IsChild(root, local).as_bool()
                || GetAncestor(local, GA_ROOT) == root;
        }
        // Multi-thread windows (e.g. Win11 Notepad RichEditD2DPT / XAML chrome
        // or WinUI3 InputSite) can hold focus on a child thread inside `root`.
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(0, &mut gui).is_ok()
            && !gui.hwndFocus.0.is_null()
            && (gui.hwndFocus == root || GetAncestor(gui.hwndFocus, GA_ROOT) == root)
    }
}

fn owner_matches(lease: [u64; 2], editing: bool, transitioning: bool) -> bool {
    OWNER.with(|owner| {
        owner.borrow().as_ref().is_some_and(|owner| {
            if owner.lease != lease || (!transitioning && owner.transition.get()) {
                return false;
            }
            // Cleanup may run after revocation but must still belong to this lease.
            if !editing {
                return true;
            }
            if owner
                .state
                .as_ref()
                .is_some_and(|state| state.poisoned.get())
            {
                return false;
            }
            // SAFETY: all handles are retained by the owner on this UI thread;
            // GetPropW reads the identity marker and does not call application code.
            unsafe {
                WaitForSingleObject(owner.process, 0) == WAIT_TIMEOUT
                    && WaitForSingleObject(owner.gone, 0) == WAIT_TIMEOUT
                    && GetPropW(owner.root, PCWSTR(owner.marker.as_ptr())).0 as u64
                        == owner.marker_value
                    && root_owns_focus(owner.root)
                    && GetAncestor(GetForegroundWindow(), GA_ROOT) == owner.root
            }
        })
    })
}
fn focused(manager: &ITfThreadMgr) -> WinResult<Option<ITfContext>> {
    // SAFETY: Thread-manager vtable outputs point to initialized, correctly typed local Option storage.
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
        // SAFETY: focus is queried on the service's UI thread.
        let native_focus = unsafe { GetFocus() };
        let equal = self.native_focus.replace(native_focus) == native_focus
            && self
                .context
                .borrow()
                .as_ref()
                .map(|context| context.as_raw())
                == next.as_ref().map(Interface::as_raw);
        if !equal {
            self.unbind();
            self.epoch.set(next_epoch());
            self.revision.set(0);
            let next_owned = next.clone().map(Rc::new);
            let old = self.context.replace(next_owned);
            drop(old);
            if let Some(ctx) = &next {
                // SAFETY: The context and sink are apartment-local COM objects; sink cookies are retained for unadvise.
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
            // SAFETY: These are the exact cookies returned by this context source; interfaces stay on their UI thread.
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
        // SAFETY: The source and cookie belong to this service activation on its owning apartment.
        unsafe {
            if let Ok(source) = self.manager.cast::<ITfSource>() {
                let _ = source.UnadviseSink(self.manager_cookie.get());
            }
        }
        // Keep the native range and transaction floor until a granted cleanup
        // or the specific composition termination callback confirms release.
        // OWNER retains this State even after the TIP object is deactivated.
        notify();
    }
    fn base(&self) -> Context {
        Context {
            epoch: self.epoch.get(),
            revision: self.revision.get(),
            composition: self.transaction.borrow().active().map(|v| v.0),
            terminal: self.transaction.borrow().terminal().cloned(),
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
        if OWNER.with(|owner| {
            owner
                .borrow()
                .as_ref()
                .and_then(|owner| owner.state.as_ref())
                .is_some_and(|state| {
                    state.composition.borrow().is_some()
                        || state.unicode_up.get().is_some()
                        || state.poisoned.get()
                })
        }) {
            return Err(domain(
                FailureKind::CleanupPending,
                "previous native text ownership is unresolved",
            ));
        }
        let manager = manager.as_ref().ok_or(E_POINTER)?.clone();
        let state = Rc::new(State {
            manager,
            client,
            context: RefCell::new(None),
            epoch: Cell::new(next_epoch()),
            revision: Cell::new(0),
            transaction: OWNER
                .with(|owner| {
                    owner.borrow().as_ref().and_then(|owner| {
                        owner.state.as_ref().map(|state| state.transaction.clone())
                    })
                })
                .unwrap_or_default(),
            native_focus: Cell::new(HWND::default()),
            unicode_up: Cell::new(None),
            mutated: Cell::new(false),
            poisoned: Cell::new(false),
            composition: RefCell::new(None),
            manager_cookie: Cell::new(0),
            context_cookies: RefCell::new(Vec::new()),
            alive: Cell::new(true),
            editing: Cell::new(false),
            edit_depth: Cell::new(0),
        });
        // SAFETY: The apartment-local thread manager owns this event sink until its cookie is unadvised.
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
        let old = self.state.replace(Some(state.clone()));
        drop(old);
        let old = OWNER.with(|owner| {
            owner
                .borrow_mut()
                .as_mut()
                .and_then(|owner| owner.state.replace(state.clone()))
        });
        drop(old);
        state.bind()?;
        Ok(())
    }
    fn Deactivate(&self) -> WinResult<()> {
        let state = self.state.borrow_mut().take();
        if let Some(state) = state {
            ACTIVE.with(|active| {
                let mut active = active.borrow_mut();
                if active
                    .as_ref()
                    .is_some_and(|active| active.ptr_eq(&Rc::downgrade(&state)))
                {
                    active.take();
                }
            });
            state.deactivate();
        }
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
            // SAFETY: TSF supplies a live edit record in the current UI apartment; output arrays have valid capacity.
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
    fn OnCompositionTerminated(
        &self,
        _cookie: u32,
        composition: Ref<ITfComposition>,
    ) -> WinResult<()> {
        if let Some(s) = self.state.upgrade() {
            let owned = s.composition.borrow().clone();
            let matches = owned
                .as_ref()
                .zip(composition.as_ref())
                .is_some_and(|(owned, ended)| {
                    match (owned.object.cast::<IUnknown>(), ended.cast::<IUnknown>()) {
                        (Ok(owned), Ok(ended)) => owned == ended,
                        _ => false,
                    }
                });
            if !matches {
                return Ok(());
            }
            if let Some(owned) = owned {
                retire_composition(&s, &owned, "app_ended")?;
            }
            notify();
        }
        Ok(())
    }
}
fn retire_composition(
    state: &State,
    expected: &Rc<ActiveComposition>,
    reason: &str,
) -> WinResult<()> {
    let retired = {
        let mut current = state.composition.borrow_mut();
        match current.as_ref() {
            Some(current) if !Rc::ptr_eq(current, expected) => {
                return Err(domain(
                    FailureKind::StaleComposition,
                    "composition changed during native callback",
                ));
            }
            Some(_) => current.take(),
            None => None,
        }
    };
    if retired.is_some() {
        state
            .transaction
            .borrow_mut()
            .end(reason)
            .map_err(model_error)?;
    }
    // Release may run application code; the ownership and transaction update
    // must both be committed before releasing the final native reference.
    drop(retired);
    Ok(())
}
unsafe fn selection(ctx: &ITfContext, cookie: u32) -> WinResult<(ITfRange, TF_SELECTIONSTYLE)> {
    // SAFETY: The caller holds a granted TSF cookie; the selection output has one initialized slot.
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
    // SAFETY: The caller holds the range edit cookie; text is copied into a bounded owned UTF-16 buffer.
    unsafe {
        let mut text = vec![0; MAX_TEXT + 1];
        let mut len = 0;
        range.GetText(cookie, 0, &mut text, &mut len)?;
        if len as usize > MAX_TEXT {
            return Err(failure("selection exceeds IME transaction limit"));
        }
        text.truncate(len as usize);
        validate_text(&text).map_err(model_error)?;
        Ok(text)
    }
}
unsafe fn set_selection(
    ctx: &ITfContext,
    range: &ITfRange,
    cookie: u32,
    style: TF_SELECTIONSTYLE,
) -> WinResult<()> {
    // SAFETY: The caller holds the write cookie; the range clone and selection style remain live through SetSelection.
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
/// Copy at most the number of input scopes supported by the text protocol.
/// A malformed list cannot authorize reading or editing this field.
///
/// # Safety
/// For counts in 1..=128, a non-null pointer must refer to that many elements.
unsafe fn copy_input_scopes(scopes: *const InputScope, count: u32) -> Option<Vec<i32>> {
    if count == 0 {
        return Some(Vec::new());
    }
    if count > 128 || scopes.is_null() {
        return None;
    }
    // SAFETY: count is within the protocol bound and the caller owns the COM array.
    Some(
        unsafe { std::slice::from_raw_parts(scopes, count as usize) }
            .iter()
            .map(|s| s.0)
            .collect(),
    )
}

fn read_input_scopes(scope: &ITfInputScope) -> Option<Vec<i32>> {
    let mut scopes = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: this interface returns a COM-allocated array on success. Copy it
    // before releasing it, including on the oversized-list rejection path.
    unsafe {
        scope.GetInputScopes(&mut scopes, &mut count).ok()?;
        let values = copy_input_scopes(scopes, count);
        CoTaskMemFree(Some(scopes.cast()));
        values
    }
}

fn apply_input_scope_property(c: &mut Context, value: &windows::Win32::System::Variant::VARIANT) {
    use windows::Win32::System::Variant::*;
    // SAFETY: GetValue returned an initialized VARIANT. Only VT_UNKNOWN
    // selects punkVal, whose borrowed lifetime ends before VariantClear.
    let scopes = unsafe {
        match value.Anonymous.Anonymous.vt {
            VT_EMPTY => return,
            VT_UNKNOWN => value
                .Anonymous
                .Anonymous
                .Anonymous
                .punkVal
                .as_ref()
                .and_then(|unknown| unknown.cast::<ITfInputScope>().ok())
                .and_then(|scope| read_input_scopes(&scope)),
            _ => None,
        }
    };
    match scopes {
        Some(scopes) => {
            c.sensitive |= scopes.iter().any(|scope| {
                matches!(
                    InputScope(*scope),
                    IS_PASSWORD
                        | IS_PRIVATE
                        | IS_NUMERIC_PASSWORD
                        | IS_NUMERIC_PIN
                        | IS_ALPHANUMERIC_PIN
                        | IS_ALPHANUMERIC_PIN_SET
                )
            });
            c.input_scopes = scopes;
        }
        None => c.sensitive = true,
    }
}

unsafe fn describe(state: &State, ctx: &ITfContext, cookie: u32) -> WinResult<Context> {
    // SAFETY: The granted cookie authorizes these apartment-local context/range reads; native outputs are owned locals.
    unsafe {
        let mut c = state.base();
        let status = ctx.GetStatus()?;
        c.read_only = status.dwDynamicFlags & TS_SD_READONLY != 0;
        c.transitory = status.dwStaticFlags & TF_SS_TRANSITORY != 0;
        let (range, style) = selection(ctx, cookie)?;
        let view = ctx.GetActiveView()?;
        let focus = GetFocus();
        let hwnd = view
            .GetWnd()
            .ok()
            .filter(|h| !h.0.is_null())
            .unwrap_or(focus);
        c.hwnd = hwnd.0 as u64;
        let control = native_control(focus);
        c.sensitive = control.sensitive;
        c.read_only |= control.read_only;
        // Input scope is optional. Never serialize surrounding text for a protected control.
        if let Ok(prop) = ctx.GetAppProperty(&GUID_PROP_INPUTSCOPE)
            && let Ok(mut value) = prop.GetValue(cookie, &range)
        {
            use windows::Win32::System::Variant::*;
            apply_input_scope_property(&mut c, &value);
            let _ = VariantClear(&mut value);
        }
        let owner_root = OWNER.with(|o| o.borrow().as_ref().map(|o| o.root));
        let allowed = owner_root.is_some_and(|owner_root| GetAncestor(hwnd, GA_ROOT) == owner_root);
        let lease = OWNER.with(|owner| owner.borrow().as_ref().map(|owner| owner.lease));
        let allowed = allowed && lease.is_some_and(|lease| owner_valid(lease, true));
        c.can_insert = allowed && !c.read_only && !c.sensitive;
        c.supported = allowed && !c.read_only && !c.sensitive;
        c.detail = if c.sensitive {
            "protected input"
        } else if c.read_only {
            "read-only context"
        } else if !allowed {
            "focus is outside the remote application"
        } else {
            "TSF native composition"
        }
        .into();
        let active_composition = state.composition.borrow().clone();
        let has_composition = active_composition.is_some();
        if !c.sensitive {
            if let Ok(acp) = range.cast::<ITfRangeACP>() {
                let mut start = 0;
                let mut len = 0;
                if acp.GetExtent(&mut start, &mut len).is_ok() {
                    c.selection = Some([start, len]);
                }
            }

            let physical_root = owner_root.and_then(physical_window_rect);
            let target_hwnd = if !focus.0.is_null() { focus } else { hwnd };
            let query_tsf_ext = |target_range: &ITfRange| -> Option<[i32; 4]> {
                let mut rect = RECT::default();
                let mut clipped = windows::core::BOOL(0);
                if view
                    .GetTextExt(cookie, target_range, &mut rect, &mut clipped)
                    .is_ok()
                    && rect.bottom > rect.top
                    && (rect.left != 0 || rect.top != 0 || rect.right != 0 || rect.bottom != 0)
                    && !clipped.as_bool()
                {
                    let phys = to_physical_screen_rect(
                        target_hwnd,
                        [rect.left, rect.top, rect.right, rect.bottom],
                    );
                    match physical_root {
                        Some(root_rect) => validate_caret_in_root(phys, root_rect),
                        None => Some(phys),
                    }
                } else {
                    None
                }
            };

            let tsf_caret = if let Some(comp_range) = active_composition
                .as_ref()
                .and_then(|active| active.object.GetRange().ok())
            {
                // Anchor an active composition at its start rather than advancing
                // to TF_ANCHOR_END on every preedit character. Try the full
                // non-empty composition range first, then its collapsed start.
                let full_ext = (!comp_range.IsEmpty(cookie).unwrap_or_default().as_bool())
                    .then(|| query_tsf_ext(&comp_range))
                    .flatten()
                    .filter(|&rect| is_usable_tsf_caret_height(rect));
                full_ext.or_else(|| {
                    let start = comp_range.Clone().ok()?;
                    start.Collapse(cookie, TF_ANCHOR_START).ok()?;
                    query_tsf_ext(&start)
                })
            } else {
                let caret = range.Clone()?;
                // For a non-empty selection (e.g. auto-selected browser address
                // bar URL), anchor the candidate popup at the start of the
                // selection where the incoming TSF composition will replace it.
                let non_empty_selection = !range.IsEmpty(cookie)?.as_bool();
                caret.Collapse(
                    cookie,
                    if non_empty_selection || style.ase == TF_AE_START {
                        TF_ANCHOR_START
                    } else {
                        TF_ANCHOR_END
                    },
                )?;
                query_tsf_ext(&caret)
            };

            let tsf_valid = tsf_caret.filter(|&rect| is_usable_tsf_caret_height(rect));
            if let Some(valid) = tsf_valid {
                c.caret = Some(valid);
                c.clipped = false;
            } else if let Some(native) =
                owner_root.and_then(|root| native_caret_rect(target_hwnd, root))
            {
                // CUAS / IMM32 apps (Qt5/Qt6, WeChat, custom editors) and transitory
                // contexts frequently return TF_E_NOLAYOUT, degenerate 1px rects, or
                // clipped/zero rects from GetTextExt. Fall back directly to standard
                // IMM32 and Win32 caret coordinates on the same UI thread.
                c.caret = Some(native);
                c.clipped = false;
            } else if let Some(degenerate) = tsf_caret.filter(|_| !has_composition) {
                c.caret = Some(degenerate);
                c.clipped = false;
            } else {
                c.caret = None;
                c.clipped = true;
            }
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
    // SAFETY: The range remains live while the ACP interface writes bounded extent outputs.
    unsafe {
        let acp: ITfRangeACP = range.cast()?;
        let mut start = 0;
        let mut length = 0;
        acp.GetExtent(&mut start, &mut length)?;
        Ok([start, length])
    }
}
unsafe fn surrounding(state: &State, selection: &ITfRange, cookie: u32) -> WinResult<Surrounding> {
    // SAFETY: The caller owns the read/edit cookie; cloned ranges and bounded text buffers remain in this apartment.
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
        let active = state.composition.borrow().clone();
        let composition = active
            .and_then(|active| active.object.GetRange().ok())
            .and_then(|r| extent(&r).ok())
            .map(|[s, n]| [(s - start) as u32, n as u32]);
        let result = Surrounding {
            text,
            selection: [(selected - start) as u32, length as u32],
            composition,
        };
        result.validate().map_err(model_error)?;
        Ok(result)
    }
}
unsafe fn apply(state: &Rc<State>, ctx: &ITfContext, cookie: u32, op: &Operation) -> WinResult<()> {
    // SAFETY: The granted write cookie, apartment-local state and validated operation bound every range mutation.
    unsafe {
        op.validate().map_err(model_error)?;
        let context = describe(state, ctx, cookie)?;
        if matches!(op, Operation::Snapshot) {
            return Ok(());
        }
        if context.sensitive {
            return Err(domain(FailureKind::Sensitive, context.detail));
        }
        if context.read_only {
            return Err(domain(FailureKind::ReadOnly, context.detail));
        }
        if !context.can_insert && matches!(op, Operation::Insert { .. }) {
            return Err(domain(
                FailureKind::FocusLost,
                "insertion context is not authorized",
            ));
        }
        if !context.supported && !matches!(op, Operation::Insert { .. } | Operation::Abort { .. }) {
            return Err(domain(FailureKind::Unavailable, context.detail));
        }
        match op {
            Operation::Insert {
                context: epoch,
                transaction,
                text,
            } => {
                if *epoch != state.epoch.get() {
                    return Err(domain(
                        FailureKind::StaleContext,
                        "text context changed before insert",
                    ));
                }
                state
                    .transaction
                    .borrow()
                    .check_new(*transaction)
                    .map_err(model_error)?;
                let insert: ITfInsertAtSelection = ctx.cast()?;
                state.mutated.set(true);
                // Request the returned range (NOQUERY requires a null output,
                // unlike the generated Rust method's non-null return contract).
                let range = insert.InsertTextAtSelection(
                    cookie,
                    INSERT_TEXT_AT_SELECTION_FLAGS(0),
                    &text_store_newlines(text),
                )?;
                range.Collapse(cookie, TF_ANCHOR_END)?;
                set_selection(
                    ctx,
                    &range,
                    cookie,
                    TF_SELECTIONSTYLE {
                        ase: TF_AE_END,
                        fInterimChar: false.into(),
                    },
                )?;
                state
                    .transaction
                    .borrow_mut()
                    .inserted(*transaction)
                    .map_err(model_error)?;
            }
            Operation::Snapshot => {}
            Operation::Abort { composition } => {
                if state
                    .transaction
                    .borrow()
                    .active()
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
                    return Err(domain(
                        FailureKind::StaleContext,
                        "text context changed before composition began",
                    ));
                }
                state
                    .transaction
                    .borrow()
                    .check_new(*composition)
                    .map_err(model_error)?;
                let (range, style) = selection(ctx, cookie)?;
                let original = read_text(&range, cookie).ok();
                let compositions: ITfContextComposition = ctx.cast()?;
                let sink: ITfCompositionSink = CompositionSink {
                    state: Rc::downgrade(state),
                    _count: Count::new(),
                }
                .into();
                state.mutated.set(true);
                let object = compositions.StartComposition(cookie, &range, &sink)?;
                state
                    .transaction
                    .borrow_mut()
                    .begin(*composition)
                    .map_err(model_error)?;
                let active = Rc::new(ActiveComposition {
                    context: ctx.clone(),
                    dirty: Cell::new(false),
                    wrote_preedit: Cell::new(false),
                    object,
                    expected: RefCell::new(original.clone()),
                    original,
                    style,
                });
                let old = state.composition.replace(Some(active));
                drop(old);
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
                    .map_err(model_error)?;
                let active =
                    state.composition.borrow().clone().ok_or_else(|| {
                        domain(FailureKind::StaleComposition, "composition ended")
                    })?;
                let range = active.object.GetRange()?;
                let preedit = preedit
                    .for_document(text_store_newlines(&preedit.text))
                    .map_err(model_error)?;
                state.mutated.set(true);
                range.SetText(cookie, 0, &preedit.text)?;
                active.wrote_preedit.set(true);
                let actual = read_text(&range, cookie)?;
                *active.expected.borrow_mut() = Some(actual.clone());
                let preedit = preedit.for_document(actual).map_err(model_error)?;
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
                    return Err(domain(
                        FailureKind::OutcomeUnknown,
                        "APP truncated composition",
                    ));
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
                    .applied(*composition, *serial)
                    .map_err(model_error)?;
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
                    .map_err(model_error)?;
                let active =
                    state.composition.borrow().clone().ok_or_else(|| {
                        domain(FailureKind::StaleComposition, "composition ended")
                    })?;
                let range = active.object.GetRange()?;
                state.mutated.set(true);
                ctx.GetProperty(&GUID_PROP_ATTRIBUTE)?
                    .Clear(cookie, &range)?;
                range.SetText(cookie, 0, &text_store_newlines(text))?;
                let actual = read_text(&range, cookie)?;
                *active.expected.borrow_mut() = Some(actual);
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
                active.object.EndComposition(cookie)?;
                retire_composition(state, &active, "committed")?;
            }
            Operation::Cancel {
                composition,
                serial,
            } => {
                state
                    .transaction
                    .borrow()
                    .check(*composition, *serial)
                    .map_err(model_error)?;
                cancel(state, ctx, cookie)?;
            }
        }
        Ok(())
    }
}
unsafe fn cancel(state: &State, ctx: &ITfContext, cookie: u32) -> WinResult<()> {
    // SAFETY: The original composition range is retained and this callback holds its write edit cookie.
    unsafe {
        let saved = state.composition.borrow().clone();
        if let Some(active) = saved {
            let expected = active.expected.borrow().clone();
            let range = active.object.GetRange()?;
            let dirty = active.dirty.get()
                || expected.as_ref().is_some_and(|exp| {
                    !read_text(&range, cookie).is_ok_and(|current| current == *exp)
                });
            state.mutated.set(true);
            ctx.GetProperty(&GUID_PROP_ATTRIBUTE)?
                .Clear(cookie, &range)?;
            if should_restore_on_cancel(dirty, active.wrote_preedit.get()) {
                if let Some(original) = active.original.as_deref() {
                    range.SetText(cookie, 0, original)?;
                    set_selection(ctx, &range, cookie, active.style)?;
                } else if expected.is_some() {
                    // An oversized selection was already replaced by preedit;
                    // clear the composition text cleanly like native IMEs.
                    range.SetText(cookie, 0, &[])?;
                    range.Collapse(cookie, TF_ANCHOR_START)?;
                    set_selection(
                        ctx,
                        &range,
                        cookie,
                        TF_SELECTIONSTYLE {
                            ase: TF_AE_END,
                            fInterimChar: false.into(),
                        },
                    )?;
                }
            }
            active.object.EndComposition(cookie)?;
            retire_composition(
                state,
                &active,
                if dirty {
                    "external_edit_preserved"
                } else {
                    "cancelled"
                },
            )?;
        }
        Ok(())
    }
}
fn profile_status(operation: &'static str, status: HRESULT) -> WinResult<()> {
    if status == S_OK {
        Ok(())
    } else {
        // These two profile APIs document meaningful S_FALSE results. The
        // generated Result<()> wrappers erase them, so retain the raw code.
        Err(windows::core::Error::new(
            status,
            format!("{operation} did not confirm success ({status:?})"),
        ))
    }
}
fn active_profile(profiles: &ITfInputProcessorProfileMgr) -> WinResult<TF_INPUTPROCESSORPROFILE> {
    let mut profile = TF_INPUTPROCESSORPROFILE::default();
    // SAFETY: this apartment owns the COM interface and the initialized output
    // remains valid for the raw call; no RefCell borrow crosses COM.
    let status = unsafe {
        (profiles.vtable().GetActiveProfile)(
            profiles.as_raw(),
            &GUID_TFCAT_TIP_KEYBOARD,
            &mut profile,
        )
    };
    profile_status("GetActiveProfile", status)?;
    if !matches!(
        profile.dwProfileType,
        TF_PROFILETYPE_INPUTPROCESSOR | TF_PROFILETYPE_KEYBOARDLAYOUT
    ) {
        return Err(domain(
            FailureKind::Unavailable,
            "active keyboard profile has no restorable type",
        ));
    }
    Ok(profile)
}
fn activate_profile(
    profiles: &ITfInputProcessorProfileMgr,
    profile: &TF_INPUTPROCESSORPROFILE,
) -> WinResult<()> {
    activate_profile_with_flags(profiles, profile, 0)
}
fn activate_profile_with_flags(
    profiles: &ITfInputProcessorProfileMgr,
    profile: &TF_INPUTPROCESSORPROFILE,
    flags: u32,
) -> WinResult<()> {
    // SAFETY: the saved profile's fields and COM interface remain valid for
    // this UI-apartment call; only explicit thread-scoped flags are passed.
    let status = unsafe {
        (profiles.vtable().ActivateProfile)(
            profiles.as_raw(),
            profile.dwProfileType,
            profile.langid,
            &profile.clsid,
            &profile.guidProfile,
            profile.hkl,
            flags,
        )
    };
    profile_status("ActivateProfile", status)
}
fn profile_key(profile: &TF_INPUTPROCESSORPROFILE) -> (u32, u16, GUID, GUID, usize) {
    (
        profile.dwProfileType,
        profile.langid,
        profile.clsid,
        profile.guidProfile,
        profile.hkl.0 as usize,
    )
}
fn confirm_profile(
    expected: &TF_INPUTPROCESSORPROFILE,
    actual: &TF_INPUTPROCESSORPROFILE,
) -> WinResult<()> {
    if profile_key(expected) == profile_key(actual) {
        Ok(())
    } else {
        Err(domain(
            FailureKind::CleanupPending,
            format!(
                "keyboard profile restoration mismatch: expected {:?}, observed {:?}",
                profile_key(expected),
                profile_key(actual)
            ),
        ))
    }
}
fn restore() -> WinResult<()> {
    let owner = OWNER.with(|owner| {
        owner.borrow().as_ref().map(|owner| {
            (
                owner.lease,
                owner.previous,
                owner.transition.clone(),
                owner.profile_touched,
            )
        })
    });
    let Some((lease, previous, transition, profile_touched)) = owner else {
        return Ok(());
    };
    let _transition = Transition::enter(transition)?;
    release_unicode()?;
    if OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .and_then(|owner| owner.state.as_ref())
            .is_some_and(|state| state.composition.borrow().is_some())
    }) {
        return Err(domain(
            FailureKind::CleanupPending,
            "native composition is still owned",
        ));
    }
    if profile_touched {
        let p = previous;
        // SAFETY: Profile interfaces and saved profile values belong to this UI apartment; no process/session-wide flags are used.
        unsafe {
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let languages: ITfInputProcessorProfiles = profiles.cast()?;
            languages.ChangeCurrentLanguage(p.langid)?;
            activate_profile(&profiles, &p)?;
            confirm_profile(&p, &active_profile(&profiles)?)?;
        }
    }
    let owner = OWNER
        .with(|owner| {
            let mut owner = owner.borrow_mut();
            if owner.as_ref().is_some_and(|owner| owner.lease == lease) {
                owner.take()
            } else {
                None
            }
        })
        .ok_or_else(|| {
            domain(
                FailureKind::CleanupPending,
                "text owner changed during profile restoration",
            )
        })?;
    RETIRED.with(|retired| *retired.borrow_mut() = Some((owner.pid, owner.lease)));
    let completed = owner.cleanup.clone();
    let released = owner.released.clone();
    drop(owner);
    if let Some(completed) = completed {
        completed.complete(&Reply::accepted(Context::default()));
    }
    // SAFETY: this event was opened for this exact host PID and lease. Signal
    // only after the composition, profile, watcher and dispatcher were released.
    unsafe { SetEvent(HANDLE(released.as_raw_handle()))? };
    Ok(())
}
#[implement(ITfEditSession)]
struct Edit {
    state: Rc<State>,
    context: ITfContext,
    epoch: u64,
    op: Option<Operation>,
    mapping: Option<Mapping>,
    cleanup: Option<Rc<DetachWork>>,
    lease: [u64; 2],
    cleanup_composition: Option<u64>,
    _count: Count,
}
impl ITfEditSession_Impl for Edit_Impl {
    fn DoEditSession(&self, cookie: u32) -> WinResult<()> {
        self.state.edit_depth.set(self.state.edit_depth.get() + 1);
        let _edit_call = EditCall(&self.state);
        // SAFETY: TSF grants the cookie for this retained context; the lease is rechecked before any edit.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            if !owner_valid(self.lease, self.op.is_some()) {
                return Err(domain(
                    FailureKind::FocusLost,
                    "text lease revoked or focus moved",
                ));
            }
            if self.op.is_none()
                && self.state.transaction.borrow().active().is_some()
                && self
                    .state
                    .transaction
                    .borrow()
                    .active()
                    .map(|value| value.0)
                    != self.cleanup_composition
            {
                return Err(domain(
                    FailureKind::StaleComposition,
                    "cleanup composition already changed",
                ));
            }
            if self.mapping.as_ref().is_some_and(Mapping::cancelled) {
                return Err(domain(
                    FailureKind::Cancelled,
                    "request cancelled before edit grant",
                ));
            }
            if self.op.is_some()
                && (!self.state.alive.get() || self.epoch != self.state.epoch.get())
            {
                return Err(domain(
                    FailureKind::StaleContext,
                    "focus context expired before edit grant",
                ));
            }
            self.state.mutated.set(false);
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
            Ok(Reply {
                accepted: result.is_ok(),
                failure: result.as_ref().err().map(|error| {
                    if self.state.mutated.get() {
                        Failure::new(FailureKind::OutcomeUnknown, error.to_string())
                    } else {
                        classify(error)
                    }
                }),
                detail: result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "applied".into()),
                context: snapshot,
            })
        }))
        .unwrap_or_else(|_| Err(domain(FailureKind::OutcomeUnknown, "text edit panicked")));
        let reply = result.unwrap_or_else(|e| Reply {
            accepted: false,
            failure: Some(classify(&e)),
            detail: e.to_string(),
            context: self.state.base(),
        });
        if reply
            .failure
            .as_ref()
            .is_some_and(|failure| failure.kind == FailureKind::OutcomeUnknown)
        {
            self.state.poisoned.set(true);
        }
        if let Some(mapping) = &self.mapping {
            let _ = mapping.write(&reply);
        }
        if let Some(cleanup) = &self.cleanup {
            if reply.accepted {
                // Restore only after this edit callback releases its document
                // lock. Every concurrent Detach stays attached to this work.
                cleanup.stage.set(DetachStage::RestoreQueued);
            } else {
                complete_detach(cleanup, &reply);
            }
        }
        if !matches!(self.op, Some(Operation::Snapshot)) {
            notify();
        }
        Ok(())
    }
}
fn cleanup(state: Rc<State>, detach: bool, mapping: Option<Mapping>) -> anyhow::Result<()> {
    if detach {
        return detach_owner(mapping);
    }
    schedule_cleanup(state, false, mapping, None)
}
fn complete_detach(work: &Rc<DetachWork>, reply: &Reply) {
    // Errors retain OWNER and permit a later explicit cleanup attempt. A
    // successful restore has already retired OWNER and completed all waiters.
    let old = OWNER.with(|owner| {
        let mut owner = owner.borrow_mut();
        owner.as_mut().and_then(|owner| {
            if owner
                .cleanup
                .as_ref()
                .is_some_and(|pending| Rc::ptr_eq(pending, work))
            {
                owner.cleanup.take()
            } else {
                None
            }
        })
    });
    drop(old);
    work.complete(reply);
}
fn detach_owner(mapping: Option<Mapping>) -> anyhow::Result<()> {
    let (work, start) = OWNER.with(|owner| {
        let mut owner = owner.borrow_mut();
        let owner = owner
            .as_mut()
            .ok_or_else(|| domain(FailureKind::Cancelled, "text owner ended"))?;
        let start = owner.cleanup.is_none();
        let work = owner
            .cleanup
            .get_or_insert_with(|| Rc::new(DetachWork::default()))
            .clone();
        Ok::<_, windows::core::Error>((work, start))
    })?;
    work.add(mapping)?;
    if start {
        wake_cleanup();
    }
    Ok(())
}
fn wake_cleanup() {
    let root = OWNER.with(|owner| owner.borrow().as_ref().map(|owner| owner.dispatcher.hwnd));
    if let Some(root) = root {
        // SAFETY: a metadata-only message to this lease's UI-thread window.
        let _ = unsafe { PostMessageW(Some(root), CLEANUP_WAKE, WPARAM(0), LPARAM(0)) };
    }
}
fn drive_detach() {
    let pending = OWNER.with(|owner| {
        owner.borrow().as_ref().and_then(|owner| {
            owner
                .cleanup
                .as_ref()
                .map(|work| (work.clone(), owner.state.clone()))
        })
    });
    let Some((work, state)) = pending else { return };
    if state
        .as_ref()
        .is_some_and(|state| state.edit_depth.get() != 0)
    {
        return; // EditCall wakes us once the outer callback has returned.
    }
    let result = match work.stage.get() {
        DetachStage::Queued => {
            if let Some(state) = state.filter(|state| state.composition.borrow().is_some()) {
                work.stage.set(DetachStage::Editing);
                schedule_cleanup(state, true, None, Some(work.clone()))
            } else {
                work.stage.set(DetachStage::Restoring);
                restore().map_err(Into::into)
            }
        }
        DetachStage::RestoreQueued => {
            work.stage.set(DetachStage::Restoring);
            restore().map_err(Into::into)
        }
        DetachStage::Editing | DetachStage::Restoring | DetachStage::Done => return,
    };
    if let Err(error) = result {
        complete_detach(
            &work,
            &Reply::rejected(classify_any(&error), Context::default()),
        );
    }
}
fn schedule_cleanup(
    state: Rc<State>,
    detach: bool,
    mapping: Option<Mapping>,
    cleanup: Option<Rc<DetachWork>>,
) -> anyhow::Result<()> {
    let lease = OWNER
        .with(|owner| owner.borrow().as_ref().map(|owner| owner.lease))
        .ok_or_else(|| failure("text lease ended"))?;
    let cleanup_composition = state.transaction.borrow().active().map(|value| value.0);
    let composition = state.composition.borrow().clone();
    let context = composition.as_ref().map(|c| c.context.clone());
    if let Some(context) = context {
        let session: ITfEditSession = Edit {
            epoch: state.epoch.get(),
            state: state.clone(),
            context: context.clone(),
            op: None,
            mapping,
            cleanup,
            lease,
            cleanup_composition,
            _count: Count::new(),
        }
        .into();
        // SAFETY: The retained context/client belong to this apartment; TSF retains the COM edit session for async execution.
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
                failure: None,
                detail: "detached".into(),
                context: state.base(),
            })?;
        }
    }
    Ok(())
}
fn request(mapping: Mapping, op: Option<Operation>) -> anyhow::Result<()> {
    if mapping.cancelled() {
        return Err(domain(FailureKind::Cancelled, "text request already cancelled").into());
    }
    // The same lease's explicit Detach joins owner-gone cleanup even when the
    // profile API is pumping messages during restoration. It must not receive
    // a transient CleanupPending as its final answer while restore succeeds.
    if op.is_none() {
        return detach_owner(Some(mapping));
    }
    anyhow::ensure!(
        !OWNER.with(|owner| owner
            .borrow()
            .as_ref()
            .is_some_and(|owner| owner.transition.get())),
        domain(
            FailureKind::CleanupPending,
            "text profile transition in progress"
        )
    );
    let observer = OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .filter(|owner| owner.observer_mode)
            .map(|owner| {
                (
                    owner.lease,
                    owner.observer_epoch,
                    owner.observer_reason.clone(),
                    owner.observer_retries_left,
                )
            })
    });
    if let Some((lease_id, epoch, mut reason, retries_left)) = observer {
        let mut upgraded = false;
        if matches!(op, Some(Operation::Snapshot))
            && retries_left > 0
            && owner_valid(lease_id, true)
        {
            OWNER.with(|owner| {
                if let Some(owner) = owner
                    .borrow_mut()
                    .as_mut()
                    .filter(|owner| owner.lease == lease_id)
                {
                    owner.observer_retries_left = owner.observer_retries_left.saturating_sub(1);
                }
            });
            match activate_owned_proxy() {
                Ok(()) => {
                    adopt_active_proxy()?;
                    upgraded = true;
                }
                Err(error)
                    if matches!(
                        classify(&error).kind,
                        FailureKind::Unavailable | FailureKind::Native { .. }
                    ) =>
                {
                    rollback_touched_profile(lease_id)?;
                    let detail = error.to_string();
                    let permanent = is_cached_tip_dll_error(&error);
                    OWNER.with(|owner| {
                        if let Some(owner) = owner
                            .borrow_mut()
                            .as_mut()
                            .filter(|owner| owner.lease == lease_id)
                        {
                            owner.observer_reason = Some(detail.clone());
                            if permanent {
                                owner.observer_retries_left = 0;
                            }
                        }
                    });
                    reason = Some(detail);
                }
                Err(_) => {}
            }
        }
        if !upgraded {
            let detail = observer_detail(reason.as_deref());
            let context = observer_context(epoch, &detail);
            if matches!(op, Some(Operation::Snapshot)) {
                mapping.write(&Reply::accepted(context))?;
            } else {
                mapping.write(&Reply::rejected(
                    Failure::new(
                        FailureKind::Unavailable,
                        "TSF native composition unavailable in observer mode",
                    ),
                    context,
                ))?;
            }
            return Ok(());
        }
    }
    if active().is_err() && matches!(op, Some(Operation::Snapshot)) {
        // Windows may deactivate a thread's TIP when focus or the session's
        // input profile changes. Reacquire only while this connection owns
        // a live lease, without replaying any old editing operation.
        activate_owned_proxy()?;
    }
    let state = active()?;
    if let Some(Operation::Abort { composition }) = op.as_ref() {
        if state
            .transaction
            .borrow()
            .active()
            .is_some_and(|a| a.0 == *composition)
        {
            return cleanup(state, false, Some(mapping));
        }
        mapping.write(&Reply {
            accepted: true,
            failure: None,
            detail: "composition already ended".into(),
            context: state.base(),
        })?;
        return Ok(());
    }
    let Some(context) = state.bind()? else {
        let context = legacy_context(&state);
        if let Some(Operation::Insert {
            context: epoch,
            transaction,
            text,
        }) = op.as_ref()
        {
            let result = insert_unicode(&state, *epoch, *transaction, text, &context);
            mapping.write(&match result {
                Ok(()) => Reply::accepted(legacy_context(&state)),
                Err(error) => Reply::rejected(classify(&error), context),
            })?;
            return Ok(());
        }
        mapping.write(&Reply {
            accepted: matches!(op, Some(Operation::Snapshot)),
            failure: (!matches!(op, Some(Operation::Snapshot)))
                .then(|| Failure::new(FailureKind::Unavailable, "text context unavailable")),
            detail: "no TSF edit context".into(),
            context,
        })?;
        return Ok(());
    };
    if let Some(context) = blocked_context(&state, &context)? {
        if let Some(Operation::Insert {
            context: epoch,
            transaction,
            text,
        }) = op.as_ref()
        {
            let result = insert_unicode(&state, *epoch, *transaction, text, &context);
            mapping.write(&match result {
                Ok(()) => Reply::accepted(legacy_context(&state)),
                Err(error) => Reply::rejected(classify(&error), context),
            })?;
            return Ok(());
        }
        mapping.write(&Reply {
            accepted: matches!(op, Some(Operation::Snapshot)),
            failure: (!matches!(op, Some(Operation::Snapshot)))
                .then(|| Failure::new(FailureKind::Unavailable, "text context unavailable")),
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
        mapping: Some(mapping),
        cleanup: None,
        lease: OWNER
            .with(|owner| owner.borrow().as_ref().map(|owner| owner.lease))
            .ok_or_else(|| failure("text lease ended"))?,
        cleanup_composition: None,
        _count: Count::new(),
    }
    .into();
    // SAFETY: The retained context/client belong to this apartment and TSF owns the asynchronous edit-session callback.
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
    // SAFETY: Context interfaces and native focus queries are used only on their target UI thread.
    unsafe {
        let mut result = legacy_context(state);
        let control = native_control(GetFocus());
        result.read_only = control.read_only;
        result.sensitive = control.sensitive;
        if result.read_only || result.sensitive {
            result.can_insert = false;
            result.detail = if result.sensitive {
                "protected input"
            } else {
                "read-only control"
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
            result.can_insert = false;
            result.detail = if result.read_only {
                "read-only context"
            } else {
                "TSF input disabled or empty"
            }
            .into();
            let focus = GetFocus();
            result.hwnd = if !focus.0.is_null() {
                focus.0 as u64
            } else {
                context
                    .GetActiveView()
                    .and_then(|v| v.GetWnd())
                    .map(|h| h.0 as u64)
                    .unwrap_or(0)
            };
            return Ok(Some(result));
        }
        Ok(None)
    }
}
fn legacy_context(state: &State) -> Context {
    let mut result = state.base();
    // SAFETY: called only on the target UI thread, querying its current focus.
    let (focus, control) = unsafe {
        let focus = GetFocus();
        (focus, native_control(focus))
    };
    result.hwnd = focus.0 as u64;
    result.read_only = control.read_only;
    result.sensitive = control.sensitive;
    let owner_info = OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .map(|owner| (owner.lease, owner.root))
    });
    let lease = owner_info.map(|(lease, _)| lease);
    let root = owner_info.map(|(_, root)| root).unwrap_or(focus);
    result.can_insert = control.unicode_fallback
        && !control.read_only
        && !control.sensitive
        && lease.is_some_and(|lease| owner_valid(lease, true));
    if !control.sensitive && !focus.0.is_null() {
        result.caret = native_caret_rect(focus, root);
        result.clipped = result.caret.is_none();
    }
    result.detail = if control.sensitive {
        "protected input"
    } else if control.read_only {
        "read-only control"
    } else if result.can_insert {
        "Unicode input available; native composition unavailable"
    } else {
        "no editable native text context"
    }
    .into();
    result
}
fn unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE
                    | if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}
fn pending_unicode(text: &[u16], accepted: usize) -> Option<u16> {
    if accepted % 2 == 1 {
        text.get(accepted / 2).copied()
    } else {
        None
    }
}
fn unicode_text(text: &[u16]) -> Vec<u16> {
    // Win32 WM_CHAR editors consume CR for Enter; collapse CRLF once before
    // converting the text-store logical LF representation to that input form.
    text_store_newlines(text)
        .into_iter()
        .map(|unit| if unit == 10 { 13 } else { unit })
        .collect()
}
fn insert_unicode(
    state: &State,
    epoch: u64,
    transaction: u64,
    text: &[u16],
    context: &Context,
) -> WinResult<()> {
    if epoch != state.epoch.get() {
        return Err(domain(
            FailureKind::StaleContext,
            "text context changed before insertion",
        ));
    }
    if context.sensitive {
        return Err(domain(FailureKind::Sensitive, "protected input"));
    }
    if context.read_only {
        return Err(domain(FailureKind::ReadOnly, "read-only input"));
    }
    if !context.can_insert {
        // SAFETY: querying current UI-thread focus class name to allow
        // out-of-process UIA-verified WinUI 3 / CoreWindow input sites.
        let focus = unsafe { GetFocus() };
        if !crate::uia::is_input_site_hwnd(focus) {
            return Err(domain(
                FailureKind::Unavailable,
                "Unicode insertion is unavailable",
            ));
        }
    }
    state
        .transaction
        .borrow()
        .check_new(transaction)
        .map_err(model_error)?;
    let lease = OWNER
        .with(|owner| owner.borrow().as_ref().map(|owner| owner.lease))
        .ok_or_else(|| domain(FailureKind::Cancelled, "text lease ended"))?;
    if !owner_valid(lease, true) {
        return Err(domain(FailureKind::FocusLost, "text input focus changed"));
    }
    let text = unicode_text(text);
    let inputs: Vec<_> = text
        .iter()
        .flat_map(|unit| [unicode_input(*unit, false), unicode_input(*unit, true)])
        .collect();
    // SAFETY: INPUT union selects KEYBDINPUT and the bounded vector is retained
    // through SendInput. Native focus and exact lease were checked above.
    let count = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
    state.unicode_up.set(pending_unicode(&text, count));
    if count != inputs.len() {
        state.poisoned.set(true);
        // Only the missing UP may be retried. Never replay already accepted text.
        let _ = release_unicode();
        return Err(domain(
            FailureKind::OutcomeUnknown,
            format!(
                "Unicode input accepted {count}/{} native records; text must not be replayed",
                inputs.len()
            ),
        ));
    }
    state
        .transaction
        .borrow_mut()
        .inserted(transaction)
        .map_err(model_error)?;
    notify();
    Ok(())
}
fn release_unicode() -> WinResult<()> {
    let state = OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .and_then(|owner| owner.state.clone())
    });
    if let Some(state) = state
        && let Some(unit) = state.unicode_up.get()
    {
        // SAFETY: an UP only is emitted for the one Unicode DOWN proven accepted
        // by this lease. Failed release retains ownership for the next cleanup.
        if unsafe { SendInput(&[unicode_input(unit, true)], size_of::<INPUT>() as i32) } != 1 {
            return Err(domain(
                FailureKind::CleanupPending,
                "Unicode key release was not accepted",
            ));
        }
        state.unicode_up.set(None);
    }
    Ok(())
}
#[derive(Debug, Default, Eq, PartialEq)]
struct NativeControl {
    read_only: bool,
    sensitive: bool,
    /// Authorizes `SendInput(KEYEVENTF_UNICODE)` commit fallback in
    /// `legacy_context` when no TSF `ITfContext` is bound at all. When a live
    /// TSF or CUAS transitory `ITfContext` IS bound, Win32 `EDIT` and
    /// `RichEdit` controls participate in native inline composition unless
    /// `read_only` or `sensitive` is set.
    unicode_fallback: bool,
}

fn should_restore_on_cancel(dirty: bool, wrote_preedit: bool) -> bool {
    !dirty && wrote_preedit
}
/// Reject degenerate 1-3px tall rects returned by Qt/CUAS editors when
/// `GetTextExt` is queried on a collapsed mid-composition anchor.
fn is_usable_tsf_caret_height(rect: [i32; 4]) -> bool {
    rect[3].saturating_sub(rect[1]) >= 4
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
    // Reject full-window or full-pane rectangles masquerading as a caret.
    if width >= root_w.saturating_sub(16) && height >= root_h.saturating_sub(16) {
        return None;
    }
    Some([left, top, right, bottom])
}

fn observer_context(epoch: u64, fallback_detail: &str) -> Context {
    let mut result = Context {
        epoch,
        ..Context::default()
    };
    // SAFETY: called only on the target UI thread, querying its current focus.
    let (focus, control) = unsafe {
        let focus = GetFocus();
        (focus, native_control(focus))
    };
    let owner_info = OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .map(|owner| (owner.lease, owner.root))
    });
    let root = owner_info.map(|(_, root)| root).unwrap_or(focus);
    let query_hwnd = if !focus.0.is_null() { focus } else { root };
    result.hwnd = query_hwnd.0 as u64;
    result.read_only = control.read_only;
    result.sensitive = control.sensitive;
    result.can_insert = false;
    result.supported = false;
    if !control.sensitive && !query_hwnd.0.is_null() {
        result.caret = native_caret_rect(query_hwnd, root);
        result.clipped = result.caret.is_none();
    } else {
        result.clipped = true;
    }
    result.detail = if control.sensitive {
        "protected input"
    } else if control.read_only {
        "read-only control"
    } else {
        fallback_detail
    }
    .into();
    result
}

/// Convert a screen-space rectangle produced by the current target thread into
/// physical screen pixels matching the host's PMv2 `WindowSnapshot`.
/// Zero-cost identity for Per-Monitor-Aware applications.
fn to_physical_screen_rect(hwnd: HWND, rect: [i32; 4]) -> [i32; 4] {
    // SAFETY: read-only thread DPI awareness and coordinate mapping queries.
    unsafe {
        if GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext())
            == DPI_AWARENESS_PER_MONITOR_AWARE
            || hwnd.0.is_null()
        {
            return rect;
        }
        let mut tl = POINT {
            x: rect[0],
            y: rect[1],
        };
        let mut br = POINT {
            x: rect[2],
            y: rect[3],
        };
        if LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut tl).as_bool()
            && LogicalToPhysicalPointForPerMonitorDPI(Some(hwnd), &mut br).as_bool()
            && br.y > tl.y
            && br.x >= tl.x
        {
            [tl.x, tl.y, br.x, br.y]
        } else {
            rect
        }
    }
}

fn physical_window_rect(hwnd: HWND) -> Option<RECT> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: read-only window bounds query on live HWND.
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    let [left, top, right, bottom] =
        to_physical_screen_rect(hwnd, [rect.left, rect.top, rect.right, rect.bottom]);
    Some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

fn valid_imm_client_point(hwnd: HWND, root: HWND, pt: POINT) -> bool {
    // Single-window custom canvases (e.g. Qt5/Skia where focus == root) often
    // leave IMM32 forms initialized at (0, 0) before any text box is active.
    // Dedicated child edit controls (hwnd != root) can validly place a caret at (0, 0).
    if hwnd == root && pt.x == 0 && pt.y == 0 {
        return false;
    }
    pt.x >= -4 && pt.y >= -4
}

fn combine_imm_comp_and_cand(
    comp_screen: Option<POINT>,
    cand_screen: Option<POINT>,
    font_h: i32,
) -> Option<[i32; 4]> {
    match (comp_screen, cand_screen) {
        (Some(comp), Some(cand))
            if cand.y > comp.y
                && (cand.y - comp.y) >= 4
                && (cand.y - comp.y) <= 240
                && (cand.x - comp.x).abs() <= 64 =>
        {
            Some([comp.x, comp.y, comp.x.saturating_add(2), cand.y])
        }
        (_, Some(cand)) => Some([
            cand.x,
            cand.y.saturating_sub(font_h),
            cand.x.saturating_add(2),
            cand.y,
        ]),
        (Some(comp), None) => Some([
            comp.x,
            comp.y,
            comp.x.saturating_add(2),
            comp.y.saturating_add(font_h),
        ]),
        (None, None) => None,
    }
}

/// Precision in-process caret lookup on the target UI thread when TSF
/// `GetTextExt` is unavailable or clipped:
/// 1. `WM_IME_REQUEST(IMR_QUERYCHARPOSITION)` (RichEdit, Scintilla, custom IMM32)
/// 2. `ImmGetCandidateWindow` + `ImmGetCompositionWindow` + `ImmGetCompositionFontW` (Qt5, IMM32, Win32 EDIT)
/// 3. `GetGUIThreadInfo::rcCaret` (classic Win32 `CreateCaret`)
///
/// Never fabricates a caret from the entire window rectangle so out-of-process
/// MSAA `OBJID_CARET` / UIA `TextPattern2::GetCaretRange` fallbacks can run cleanly.
fn native_caret_rect(focus: HWND, root: HWND) -> Option<[i32; 4]> {
    if focus.0.is_null() {
        return None;
    }
    // SAFETY: read-only caret/IME queries executed synchronously on the focused UI thread.
    unsafe {
        let root_hwnd = if !root.0.is_null() { root } else { focus };
        let root_rect = physical_window_rect(root_hwnd)?;
        let dpi = GetDpiForWindow(focus).max(96) as i32;
        let default_line_h = ((dpi * 20) / 96).max(16);

        // 1. Standard IMM32 character position query (exact screen pixels + line height).
        let mut qcp = IMECHARPOSITION {
            dwSize: size_of::<IMECHARPOSITION>() as u32,
            dwCharPos: 0,
            ..Default::default()
        };
        let mut answered = 0usize;
        if SendMessageTimeoutW(
            focus,
            WM_IME_REQUEST,
            WPARAM(IMR_QUERYCHARPOSITION as usize),
            LPARAM(&mut qcp as *mut IMECHARPOSITION as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            100,
            Some(&mut answered),
        )
        .0 != 0
            && answered != 0
            && qcp.cLineHeight > 0
            && qcp.cLineHeight <= (root_rect.bottom - root_rect.top).max(1) as u32
        {
            let h = qcp.cLineHeight as i32;
            let phys = to_physical_screen_rect(
                focus,
                [
                    qcp.pt.x,
                    qcp.pt.y,
                    qcp.pt.x.saturating_add(2),
                    qcp.pt.y.saturating_add(h),
                ],
            );
            if let Some(rect) = validate_caret_in_root(phys, root_rect) {
                return Some(rect);
            }
        }

        // 2. IMM32 HIMC candidate/composition window coordinates pushed by the app.
        let targets = if focus != root_hwnd {
            [Some(focus), Some(root_hwnd)]
        } else {
            [Some(focus), None]
        };
        for target_hwnd in targets.into_iter().flatten() {
            let himc = ImmGetContext(target_hwnd);
            if himc.0.is_null() {
                continue;
            }
            let mut logfont = LOGFONTW::default();
            let font_h =
                if ImmGetCompositionFontW(himc, &mut logfont).as_bool() && logfont.lfHeight != 0 {
                    logfont.lfHeight.unsigned_abs().clamp(10, 200) as i32
                } else {
                    default_line_h
                };

            let mut imm_rect = None;
            let mut cand_screen = None;
            let mut cand = CANDIDATEFORM::default();
            if ImmGetCandidateWindow(himc, 0, &mut cand).as_bool() {
                if cand.dwStyle == CFS_EXCLUDE
                    && cand.rcArea.bottom > cand.rcArea.top
                    && cand.rcArea.right >= cand.rcArea.left
                    && (target_hwnd != root_hwnd || cand.rcArea.left != 0 || cand.rcArea.top != 0)
                {
                    let mut tl = POINT {
                        x: cand.rcArea.left,
                        y: cand.rcArea.top,
                    };
                    let mut br = POINT {
                        x: cand.rcArea.right.max(cand.rcArea.left + 2),
                        y: cand.rcArea.bottom,
                    };
                    if ClientToScreen(target_hwnd, &mut tl).as_bool()
                        && ClientToScreen(target_hwnd, &mut br).as_bool()
                    {
                        let phys = to_physical_screen_rect(target_hwnd, [tl.x, tl.y, br.x, br.y]);
                        imm_rect = validate_caret_in_root(phys, root_rect);
                    }
                } else if (cand.dwStyle == CFS_CANDIDATEPOS || cand.dwStyle == CFS_EXCLUDE)
                    && valid_imm_client_point(target_hwnd, root_hwnd, cand.ptCurrentPos)
                {
                    let mut pt = cand.ptCurrentPos;
                    if ClientToScreen(target_hwnd, &mut pt).as_bool() {
                        cand_screen = Some(pt);
                    }
                }
            }

            if imm_rect.is_none() {
                let mut comp_screen = None;
                let mut comp = COMPOSITIONFORM::default();
                if ImmGetCompositionWindow(himc, &mut comp).as_bool()
                    && (comp.dwStyle & (CFS_POINT | CFS_FORCE_POSITION | CFS_RECT)) != 0
                    && valid_imm_client_point(target_hwnd, root_hwnd, comp.ptCurrentPos)
                {
                    let mut pt = comp.ptCurrentPos;
                    if ClientToScreen(target_hwnd, &mut pt).as_bool() {
                        comp_screen = Some(pt);
                    }
                }
                if let Some(raw) = combine_imm_comp_and_cand(comp_screen, cand_screen, font_h) {
                    let phys = to_physical_screen_rect(target_hwnd, raw);
                    imm_rect = validate_caret_in_root(phys, root_rect);
                }
            }
            let _ = ImmReleaseContext(target_hwnd, himc);
            if imm_rect.is_some() {
                return imm_rect;
            }
        }

        // 3. Classic Win32 CreateCaret coordinates on this UI thread.
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(GetCurrentThreadId(), &mut info).is_ok()
            && !info.hwndCaret.0.is_null()
            && (info.hwndCaret == focus
                || (!root.0.is_null() && GetAncestor(info.hwndCaret, GA_ROOT) == root))
            && info.rcCaret.bottom > info.rcCaret.top
        {
            let mut tl = POINT {
                x: info.rcCaret.left,
                y: info.rcCaret.top,
            };
            let mut br = POINT {
                x: info.rcCaret.right.max(info.rcCaret.left + 2),
                y: info.rcCaret.bottom,
            };
            if ClientToScreen(info.hwndCaret, &mut tl).as_bool()
                && ClientToScreen(info.hwndCaret, &mut br).as_bool()
            {
                let phys = to_physical_screen_rect(info.hwndCaret, [tl.x, tl.y, br.x, br.y]);
                return validate_caret_in_root(phys, root_rect);
            }
        }
    }
    None
}
// Inspect classic Win32 `EDIT` and `RichEdit` controls for read-only and
// password protection (`ES_PASSWORD` or an active `EM_SETPASSWORDCHAR` mask).
// Never mutate an application's editing style. When TSF / CUAS binds a live
// `ITfContext` (including `TF_SS_TRANSITORY` on `IFileSaveDialog` / Win32
// `EDIT`), these controls receive full native inline composition; if TSF is
// absent, `unicode_fallback` still permits committed Unicode insertion.
unsafe fn native_control(hwnd: HWND) -> NativeControl {
    const EM_GETPASSWORDCHAR: u32 = 0x00D2;
    // SAFETY: Class/style/password queries use the current focused HWND on its
    // own UI thread with bounded timeouts.
    unsafe {
        if hwnd.0.is_null() {
            return NativeControl::default();
        }
        let mut name = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut name);
        let name = String::from_utf16_lossy(&name[..n.max(0) as usize]).to_ascii_lowercase();
        let rich = name.starts_with("richedit");
        if name != "edit" && !rich {
            return NativeControl::default();
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let mut password_char = 0usize;
        let has_password_char = SendMessageTimeoutW(
            hwnd,
            EM_GETPASSWORDCHAR,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            50,
            Some(&mut password_char),
        )
        .0 != 0
            && password_char != 0;
        NativeControl {
            sensitive: (style & ES_PASSWORD as u32) != 0 || has_password_char,
            read_only: (style & ES_READONLY as u32) != 0,
            unicode_fallback: true,
        }
    }
}
fn attach(
    hwnd: HWND,
    owner: u32,
    notice: &str,
    lease_id: [u64; 2],
    marker: &str,
    marker_value: u64,
) -> anyhow::Result<Context> {
    let _attaching = Transition::enter(ATTACHING.with(Clone::clone))?;
    // SAFETY: This hook runs on the explicitly selected target UI thread; handles are transferred only to the matching lease.
    unsafe {
        // Because `Command::Attach` arrives synchronously via `SendMessageTimeoutW`
        // + `WH_CALLWNDPROC`, it can execute before the target thread dequeues a
        // posted `owner_message()` for an already-revoked clean lease (for
        // example right after a busy UI thread unblocks). Synchronously retire
        // that stale clean owner in-place so immediate re-attach succeeds.
        let stale_clean_owner = OWNER.with(|o| {
            let borrow = o.borrow();
            let Some(existing) = borrow.as_ref() else {
                return false;
            };
            let revoked_or_exited = WaitForSingleObject(existing.gone, 0) == WAIT_OBJECT_0
                || WaitForSingleObject(existing.process, 0) == WAIT_OBJECT_0;
            let active_state = existing.state.as_ref().is_some_and(|s| {
                s.edit_depth.get() != 0
                    || s.composition.borrow().is_some()
                    || s.unicode_up.get().is_some()
            });
            revoked_or_exited && !active_state && !existing.transition.get()
        });
        if stale_clean_owner {
            let _ = restore();
        }
        anyhow::ensure!(
            OWNER.with(|o| o.borrow().is_none()),
            domain(FailureKind::Busy, "another text controller is attached")
        );
        anyhow::ensure!(
            notice
                == format!(
                    "Local\\AnyRemote.Text.{owner}.{:016x}{:016x}.notice",
                    lease_id[0], lease_id[1]
                ),
            "unexpected IME event namespace"
        );
        let root = GetAncestor(hwnd, GA_ROOT);
        anyhow::ensure!(
            lease_id != [0, 0]
                && marker.starts_with("AnyRemote.Text.Target.")
                && marker.len() <= 128
                && marker_value != 0
                && !root.0.is_null()
                && GetPropW(root, PCWSTR(wide(marker).as_ptr())).0 as u64 == marker_value,
            "text target identity expired"
        );
        let event = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide(notice).as_ptr()))?;
        let mut event_transferred = false;
        let result = (|| -> anyhow::Result<Context> {
            let released = Rc::new(OwnedHandle::from_raw_handle(
                OpenEventW(
                    EVENT_MODIFY_STATE,
                    false,
                    PCWSTR(wide(&notice.replace(".notice", ".released")).as_ptr()),
                )?
                .0,
            ));
            let profiles: ITfInputProcessorProfileMgr =
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
            let previous = active_profile(&profiles)?;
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
            let dispatcher = CleanupWindow::new(lease_id)?;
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
            if WaitForSingleObject(gone, 0) != WAIT_TIMEOUT {
                let _ = CloseHandle(process);
                let _ = CloseHandle(gone);
                anyhow::bail!("text lease already revoked");
            }
            let stop = match CreateEventW(None, true, false, None) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(process);
                    let _ = CloseHandle(gone);
                    return Err(e.into());
                }
            };
            event_transferred = true;
            let subclass_target = if !crate::uia::is_input_site_hwnd(hwnd) {
                hwnd
            } else if GetWindowThreadProcessId(root, None) == GetCurrentThreadId() {
                root
            } else {
                anyhow::bail!("refusing to subclass InputHost input-site window");
            };
            let mut lease = Owner {
                pid: owner,
                root,
                subclassed: subclass_target,
                lease: lease_id,
                marker: wide(marker),
                marker_value,
                previous,
                state: None,
                observer_mode: false,
                observer_epoch: 0,
                observer_reason: None,
                observer_retries_left: 0,
                transition: Rc::default(),
                profile_touched: false,
                cleanup: None,
                notice: event,
                released,
                process,
                gone,
                stop,
                worker: None,
                dispatcher,
                _count: Count::new(),
            };
            anyhow::ensure!(
                SetWindowSubclass(subclass_target, Some(owner_subclass), SUBCLASS, 0).as_bool(),
                "attach IME owner cleanup"
            );
            let handles = [stop.0 as usize, process.0 as usize, gone.0 as usize];
            let target = lease.dispatcher.hwnd.0 as usize;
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
            let old = OWNER.with(|o| o.replace(Some(lease)));
            debug_assert!(old.is_none(), "attach transition must prevent replacement");
            drop(old);
            match activate_owned_proxy() {
                Ok(()) => Ok(adopt_active_proxy()?.base()),
                Err(error)
                    if matches!(
                        classify(&error).kind,
                        FailureKind::Unavailable | FailureKind::Native { .. }
                    ) =>
                {
                    // When COM TSF activation cannot complete (for example a
                    // long-running app retains a cached pre-upgrade TIP DLL
                    // instance, or ctfmon has not finished broadcasting a
                    // freshly-enabled transient profile), immediately restore
                    // the user's original input profile and stay attached in
                    // non-mutating observer mode. Transient failures keep a
                    // bounded retry budget so the next Snapshot upgrades
                    // seamlessly without trapping the user on remote IME.
                    rollback_touched_profile(lease_id)?;
                    let epoch = next_epoch();
                    let reason = error.to_string();
                    let retries = if is_cached_tip_dll_error(&error) {
                        0
                    } else {
                        OBSERVER_UPGRADE_RETRIES
                    };
                    OWNER.with(|owner| {
                        if let Some(owner) = owner
                            .borrow_mut()
                            .as_mut()
                            .filter(|owner| owner.lease == lease_id)
                        {
                            owner.observer_mode = true;
                            owner.observer_epoch = epoch;
                            owner.observer_reason = Some(reason.clone());
                            owner.observer_retries_left = retries;
                        }
                    });
                    RETIRED.with(|retired| retired.borrow_mut().take());
                    Ok(observer_context(epoch, &observer_detail(Some(&reason))))
                }
                Err(error) => Err(error.into()),
            }
        })();
        if result.is_err() {
            if OWNER.with(|o| o.borrow().is_some()) {
                if let Err(cleanup) = restore() {
                    return Err(domain(
                        FailureKind::CleanupPending,
                        format!("attach rollback incomplete: {cleanup}"),
                    )
                    .into());
                }
            } else if !event_transferred {
                let _ = CloseHandle(event);
            }
        }
        result
    }
}
fn rollback_touched_profile(lease: [u64; 2]) -> WinResult<()> {
    let info = OWNER.with(|owner| {
        owner
            .borrow()
            .as_ref()
            .filter(|owner| owner.lease == lease && owner.profile_touched)
            .map(|owner| (owner.previous, owner.transition.clone()))
    });
    let Some((previous, transition)) = info else {
        return Ok(());
    };
    let _transition = Transition::enter(transition)?;
    // SAFETY: restore the thread's original keyboard profile on this UI apartment.
    unsafe {
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let languages: ITfInputProcessorProfiles = profiles.cast()?;
        languages.ChangeCurrentLanguage(previous.langid)?;
        activate_profile(&profiles, &previous)?;
        confirm_profile(&previous, &active_profile(&profiles)?)?;
    }
    OWNER.with(|owner| {
        if let Some(owner) = owner
            .borrow_mut()
            .as_mut()
            .filter(|owner| owner.lease == lease)
        {
            owner.profile_touched = false;
        }
    });
    Ok(())
}

fn select_enabled_profile_language(
    enabled: &ITfInputProcessorProfiles,
    current: u16,
    preferred: u16,
) -> Option<u16> {
    let mut candidates = Vec::with_capacity(8);
    if current != 0 {
        candidates.push(current);
    }
    if preferred != 0 && preferred != current {
        candidates.push(preferred);
    }
    // SAFETY: TSF allocates the language list; always freed before returning.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        let mut count = 0u32;
        if enabled.GetLanguageList(&mut ptr, &mut count).is_ok() && !ptr.is_null() {
            if count <= 1024 {
                for &lang in std::slice::from_raw_parts(ptr, count as usize) {
                    if lang != 0 && !candidates.contains(&lang) {
                        candidates.push(lang);
                    }
                }
            }
            CoTaskMemFree(Some(ptr.cast()));
        }
        for lang in candidates {
            if enabled
                .IsEnabledLanguageProfile(&CLSID, lang, &PROFILE)
                .is_ok_and(|yes| yes.as_bool())
            {
                return Some(lang);
            }
        }
    }
    None
}

const OBSERVER_UPGRADE_RETRIES: u8 = 3;
const CACHED_TIP_DLL_REASON: &str = "target process retains another cached TIP DLL instance";

fn is_cached_tip_dll_error(error: &windows::core::Error) -> bool {
    error.message().contains(CACHED_TIP_DLL_REASON)
}

fn is_profile_cache_stale_status(status: HRESULT) -> bool {
    status == S_FALSE || status == E_INVALIDARG
}

fn observer_detail(reason: Option<&str>) -> String {
    match reason {
        Some(reason) if !reason.is_empty() => {
            format!("in-process IMM32/caret observation active (TSF unavailable: {reason})")
        }
        _ => "in-process IMM32/caret observation active; committed Unicode input".into(),
    }
}

fn adopt_active_proxy() -> WinResult<Rc<State>> {
    let s = active()?;
    // A selected TIP can outlive its connection. The next connection
    // has its own transaction IDs; retire the old context and counters
    // even when Windows reuses this service object without Activate.
    s.epoch.set(next_epoch());
    s.revision.set(0);
    *s.transaction.borrow_mut() = Transactions::default();
    s.poisoned.set(false);
    let old = OWNER.with(|owner| {
        owner.borrow_mut().as_mut().and_then(|owner| {
            owner.observer_mode = false;
            owner.observer_reason = None;
            owner.observer_retries_left = 0;
            owner.state.replace(s.clone())
        })
    });
    drop(old);
    RETIRED.with(|retired| retired.borrow_mut().take());
    Ok(s)
}

fn activate_owned_proxy() -> WinResult<()> {
    // SAFETY: Profile activation is confined to this owning UI thread and a still-live owner lease.
    unsafe {
        let (lease, previous_lang, transition) = OWNER
            .with(|owner| {
                owner
                    .borrow()
                    .as_ref()
                    .map(|owner| (owner.lease, owner.previous.langid, owner.transition.clone()))
            })
            .ok_or_else(|| domain(FailureKind::Cancelled, "text connection lease ended"))?;
        if !owner_valid(lease, true) {
            return Err(domain(
                FailureKind::FocusLost,
                "text target is no longer authorized and focused",
            ));
        }
        let _transition = Transition::enter(transition)?;
        let profiles: ITfInputProcessorProfileMgr =
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)?;
        let enabled: ITfInputProcessorProfiles = profiles.cast()?;
        let current_lang = enabled.GetCurrentLanguage().unwrap_or(previous_lang);
        let Some(language) = select_enabled_profile_language(&enabled, current_lang, previous_lang)
        else {
            return Err(domain(
                FailureKind::Unavailable,
                "text profile must be explicitly enabled for this user",
            ));
        };
        // Profile queries can pump messages. Check the target again immediately
        // before the only runtime mutation (thread-local activation).
        if !owner_matches(lease, true, true) {
            return Err(domain(
                FailureKind::FocusLost,
                "text target changed before profile activation",
            ));
        }
        OWNER.with(|owner| {
            if let Some(owner) = owner
                .borrow_mut()
                .as_mut()
                .filter(|owner| owner.lease == lease)
            {
                owner.profile_touched = true;
            }
        });
        if language != current_lang {
            enabled.ChangeCurrentLanguage(language)?;
        }
        let target = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_INPUTPROCESSOR,
            langid: language,
            clsid: CLSID,
            guidProfile: PROFILE,
            ..Default::default()
        };
        if let Err(first_error) = activate_profile_with_flags(&profiles, &target, 0) {
            if is_profile_cache_stale_status(first_error.code()) {
                if !owner_matches(lease, true, true) {
                    return Err(domain(
                        FailureKind::FocusLost,
                        "text target changed before profile cache refresh",
                    ));
                }
                // `select_enabled_profile_language` already verified that this
                // exact `(CLSID, language, PROFILE)` is enabled for this user.
                // Re-affirming it in-process with thread-local
                // `TF_IPPMF_ENABLEPROFILE` (never FORPROCESS/FORSESSION) forces
                // msctf.dll's per-process assembly cache to sync immediately
                // even when ctfmon's cross-process broadcast is still in flight.
                let _ = enabled.EnableLanguageProfile(&CLSID, language, &PROFILE, true);
                activate_profile_with_flags(&profiles, &target, TF_IPPMF_ENABLEPROFILE)?;
            } else {
                return Err(first_error);
            }
        }
        if !owner_matches(lease, true, true) {
            return Err(domain(
                FailureKind::FocusLost,
                "text target changed during profile activation",
            ));
        }
        if active().is_err() {
            // COM activated our CLSID in another already-loaded copy of the TIP
            // DLL inside this process (for example after reinstalling/upgrading
            // the DLL while this application stayed running). Return Unavailable
            // so attach() rolls back the profile cleanly and enters observer mode.
            return Err(domain(FailureKind::Unavailable, CACHED_TIP_DLL_REASON));
        }
        Ok(())
    }
}
/// # Safety
/// Called by Windows on the explicitly selected application thread.
pub unsafe extern "system" fn hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Windows supplies CWPSTRUCT for this hook invocation. The hook body
    // is contained so a Rust panic cannot unwind through the foreign boundary.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        if code >= 0 && lp.0 != 0 {
            let c = &*(lp.0 as *const CWPSTRUCT);
            if c.message == message()
                && let Some(name) = decode_dispatch_mapping_name(c.wParam.0 as u32, c.lParam)
                && let Ok(mapping) = Mapping::open(&name)
            {
                let command = mapping.command(c.wParam.0 as u32);
                match command {
                    Ok(Command::Attach {
                        notice,
                        lease,
                        marker,
                        value,
                    }) => {
                        if !mapping.try_claim() {
                            return;
                        }
                        let r = if mapping.cancelled() {
                            Err(anyhow::anyhow!("attach request expired"))
                        } else {
                            attach(c.hwnd, c.wParam.0 as u32, &notice, lease, &marker, value)
                        };
                        let _ = mapping.write(&match r {
                            Ok(context) => Reply {
                                accepted: true,
                                failure: None,
                                detail: "attached".into(),
                                context,
                            },
                            Err(e) => Reply {
                                accepted: false,
                                failure: Some(classify_any(&e)),
                                detail: e.to_string(),
                                context: Context::default(),
                            },
                        });
                    }
                    Ok(cmd) => {
                        if !mapping.try_claim() {
                            return;
                        }
                        let lease = match &cmd {
                            Command::Invoke { lease, .. } | Command::Detach { lease } => *lease,
                            _ => unreachable!(),
                        };
                        let owned = OWNER.with(|o| {
                            o.borrow()
                                .as_ref()
                                .is_some_and(|o| o.pid == c.wParam.0 as u32 && o.lease == lease)
                        });
                        if !owned
                            && matches!(cmd, Command::Detach { .. })
                            && RETIRED.with(|retired| {
                                *retired.borrow() == Some((c.wParam.0 as u32, lease))
                            })
                        {
                            let _ = mapping.write(&Reply::accepted(Context::default()));
                        } else if !owned {
                            let _ = mapping.write(&Reply {
                                accepted: false,
                                failure: Some(Failure::new(
                                    FailureKind::Cancelled,
                                    "text owner mismatch",
                                )),
                                detail: "IME owner mismatch".into(),
                                context: Context::default(),
                            });
                        } else {
                            let op = match cmd {
                                Command::Invoke { operation, .. } => Some(operation),
                                Command::Detach { .. } => None,
                                _ => unreachable!(),
                            };
                            // Keep a second view for immediate dispatch failures. Successful async
                            // sessions retain their own mapping until Windows grants the edit lock.
                            let backup = Mapping::open(&name);
                            if let Err(e) = request(mapping, op)
                                && let Ok(backup) = backup
                            {
                                let _ = backup.write(&Reply {
                                    accepted: false,
                                    failure: Some(classify_any(&e)),
                                    detail: e.to_string(),
                                    context: Context::default(),
                                });
                            }
                        }
                    }
                    Err(e) => {
                        let _ = mapping.write(&Reply {
                            accepted: false,
                            failure: Some(classify_any(&e)),
                            detail: e.to_string(),
                            context: Context::default(),
                        });
                    }
                }
            }
        }
    }));
    // SAFETY: continue the same Windows hook invocation with unchanged arguments.
    unsafe { CallNextHookEx(None, code, wp, lp) }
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
        // SAFETY: COM supplies output/IID pointers; nulls are rejected and the QueryInterface result owns its reference.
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
            #[allow(deprecated, reason = "Atomic::try_update is unstable on Rust 1.88")]
            let _ = LOCKS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
        Ok(())
    }
}
/// # Safety
/// Standard COM export; non-null caller pointers must be valid.
pub unsafe extern "system" fn class_object(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    // SAFETY: The COM entry contract supplies readable GUIDs and a writable output pointer; nulls are checked first.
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

/// Whether no factory, hook lease or TSF callback retains this implementation.
pub extern "system" fn can_unload() -> HRESULT {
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
            // SAFETY: COM supplies a readable GUID pointer, checked for null above.
            .position(|g| *g == unsafe { *guid })
            .ok_or(E_INVALIDARG)?;
        Ok(crate::attributes::info(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_empty_and_unreadable_scope_lists_are_distinct() {
        use windows::Win32::System::Variant::{VARIANT, VT_UNKNOWN};
        let mut context = Context::default();
        apply_input_scope_property(&mut context, &VARIANT::default());
        assert!(!context.sensitive);
        let mut missing_interface = VARIANT::default();
        // SAFETY: zero-initialized data holds a null interface pointer.
        unsafe { (*missing_interface.Anonymous.Anonymous).vt = VT_UNKNOWN };
        apply_input_scope_property(&mut context, &missing_interface);
        assert!(context.sensitive);
        let list = [IS_TEXT, IS_PASSWORD];
        // SAFETY: the two-element read uses the test array. Null and
        // oversized requests are rejected before any element access.
        unsafe {
            assert_eq!(copy_input_scopes(list.as_ptr(), 2), Some(vec![57, 31]));
            assert_eq!(copy_input_scopes(std::ptr::null(), 0), Some(vec![]));
            assert_eq!(copy_input_scopes(std::ptr::null(), 1), None);
            assert_eq!(copy_input_scopes(list.as_ptr(), 129), None);
        }
    }
    #[test]
    fn profile_confirmation_requires_s_ok_and_preserves_native_status() {
        for operation in ["GetActiveProfile", "ActivateProfile"] {
            profile_status(operation, S_OK).unwrap();
            for status in [S_FALSE, E_ACCESSDENIED, E_FAIL] {
                let error = profile_status(operation, status).unwrap_err();
                assert_eq!(error.code(), status);
                assert_eq!(
                    classify(&error).kind,
                    FailureKind::Native {
                        hresult: Some(status.0)
                    }
                );
            }
        }
    }
    #[test]
    fn profile_restoration_compares_the_exact_layout_or_idle_tip_identity() {
        let layout = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_KEYBOARDLAYOUT,
            langid: 0x0409,
            hkl: HKL(0x0409_usize as *mut _),
            ..Default::default()
        };
        let tip = TF_INPUTPROCESSORPROFILE {
            dwProfileType: TF_PROFILETYPE_INPUTPROCESSOR,
            langid: 0x0409,
            clsid: CLSID,
            guidProfile: PROFILE,
            ..Default::default()
        };
        for expected in [layout, tip] {
            confirm_profile(&expected, &expected).unwrap();
            let mut changed = [expected; 5];
            changed[0].dwProfileType ^= 3;
            changed[1].langid = 0x0804;
            changed[2].clsid = GUID::from_u128(1);
            changed[3].guidProfile = GUID::from_u128(2);
            changed[4].hkl = HKL(0x0804_usize as *mut _);
            for actual in changed {
                assert_eq!(
                    classify(&confirm_profile(&expected, &actual).unwrap_err()).kind,
                    FailureKind::CleanupPending
                );
            }
        }
    }
    fn detach_mapping() -> (Mapping, Mapping) {
        let lease = crate::bridge::unique().unwrap();
        let name = format!(
            "Local\\AnyRemote.Text.Test.{:016x}{:016x}",
            lease[0], lease[1]
        );
        // SAFETY: this query reads only the current test thread identity.
        let tid = unsafe { GetCurrentThreadId() };
        let caller =
            Mapping::create(&name, std::process::id(), tid, &Command::Detach { lease }).unwrap();
        let native = Mapping::open(&name).unwrap();
        (caller, native)
    }
    #[test]
    fn concurrent_detach_waiters_share_confirmation_after_edit_and_restore() {
        let work = DetachWork::default();
        // Owner-gone starts cleanup without a request mapping. Explicit detach
        // then arrives during edit grant; another can arrive in COM restoration.
        work.add(None).unwrap();
        work.stage.set(DetachStage::Editing);
        let (first, first_native) = detach_mapping();
        work.add(Some(first_native)).unwrap();
        work.stage.set(DetachStage::RestoreQueued);
        let (second, second_native) = detach_mapping();
        work.stage.set(DetachStage::Restoring);
        work.add(Some(second_native)).unwrap();
        assert_eq!(work.waiters.borrow().len(), 2);
        // One expired request must not cancel the other's native cleanup.
        first.cancel();
        work.complete(&Reply::accepted(Context::default()));
        assert!(first.wait().unwrap().accepted);
        assert!(second.wait().unwrap().accepted);
        assert!(work.waiters.borrow().is_empty());
        work.complete(&Reply::rejected(
            Failure::new(FailureKind::FocusLost, "late duplicate"),
            Context::default(),
        ));
        assert!(
            second.wait().unwrap().accepted,
            "a late callback cannot replace proof with failure"
        );
    }
    #[test]
    fn cleanup_dispatcher_survives_without_an_application_root_and_unregisters() {
        std::thread::spawn(|| {
            let dispatcher = CleanupWindow::new(crate::bridge::unique().unwrap()).unwrap();
            let hwnd = dispatcher.hwnd;
            let class = dispatcher.class.clone();
            let instance = dispatcher.instance;
            // SAFETY: the fresh test thread owns this invisible message-only
            // window; it creates no visible UI and injects no input.
            unsafe {
                assert!(IsWindow(Some(hwnd)).as_bool());
                assert!(!IsWindowVisible(hwnd).as_bool());
                PostMessageW(Some(hwnd), CLEANUP_WAKE, WPARAM(0), LPARAM(0)).unwrap();
                let mut message = MSG::default();
                assert!(
                    PeekMessageW(
                        &mut message,
                        Some(hwnd),
                        CLEANUP_WAKE,
                        CLEANUP_WAKE,
                        PM_REMOVE
                    )
                    .as_bool()
                );
                DispatchMessageW(&message);
                drop(dispatcher);
                assert!(!IsWindow(Some(hwnd)).as_bool());
                assert!(
                    GetClassInfoW(
                        Some(instance),
                        PCWSTR(class.as_ptr()),
                        &mut WNDCLASSW::default()
                    )
                    .is_err()
                );
            }
        })
        .join()
        .unwrap();
    }
    #[test]
    fn reentrant_profile_transition_preserves_outer_guard_and_releases_on_error() {
        let flag = Rc::new(Cell::new(false));
        let result = (|| -> WinResult<()> {
            let _outer = Transition::enter(flag.clone())?;
            assert_eq!(
                classify(&Transition::enter(flag.clone()).err().unwrap()).kind,
                FailureKind::CleanupPending
            );
            assert!(
                flag.get(),
                "rejected nested transition cannot release the outer guard"
            );
            Err(E_FAIL.into())
        })();
        assert!(result.is_err());
        assert!(!flag.get());
        drop(Transition::enter(flag.clone()).unwrap());
        assert!(!flag.get());
    }
    #[test]
    fn partial_unicode_batch_retains_only_the_missing_key_up() {
        let text = [b'a' as u16, 0xd83d, 0xde00];
        for accepted in 0..=text.len() * 2 {
            assert_eq!(
                pending_unicode(&text, accepted),
                match accepted {
                    1 => Some(b'a' as u16),
                    3 => Some(0xd83d),
                    5 => Some(0xde00),
                    _ => None,
                }
            );
        }
    }

    #[test]
    fn native_caret_validation_accepts_bar_and_rejects_whole_window() {
        let root = RECT {
            left: 200,
            top: 100,
            right: 1200,
            bottom: 900,
        };
        assert_eq!(
            validate_caret_in_root([350, 420, 350, 444], root),
            Some([350, 420, 351, 444])
        );
        assert!(is_usable_tsf_caret_height([350, 420, 351, 444]));
        assert!(!is_usable_tsf_caret_height([709, 1597, 713, 1598]));
        assert_eq!(validate_caret_in_root([200, 100, 1200, 900], root), None);
        assert_eq!(validate_caret_in_root([350, 420, 352, 420], root), None);
        assert_eq!(validate_caret_in_root([10, 420, 12, 444], root), None);
    }

    #[test]
    fn combine_imm_forms_derives_exact_line_height_and_rejects_root_origin() {
        let comp = POINT { x: 400, y: 600 };
        let cand = POINT { x: 400, y: 636 };
        assert_eq!(
            combine_imm_comp_and_cand(Some(comp), Some(cand), 24),
            Some([400, 600, 402, 636])
        );
        assert_eq!(
            combine_imm_comp_and_cand(None, Some(cand), 28),
            Some([400, 608, 402, 636])
        );
        assert_eq!(
            combine_imm_comp_and_cand(Some(comp), None, 28),
            Some([400, 600, 402, 628])
        );
        let root = HWND(0x1000 as *mut _);
        let child = HWND(0x2000 as *mut _);
        assert!(!valid_imm_client_point(root, root, POINT { x: 0, y: 0 }));
        assert!(valid_imm_client_point(child, root, POINT { x: 0, y: 0 }));
        assert!(valid_imm_client_point(root, root, POINT { x: 120, y: 800 }));
    }

    #[test]
    fn profile_cache_stale_and_observer_retry_classification() {
        assert!(is_profile_cache_stale_status(S_FALSE));
        assert!(is_profile_cache_stale_status(E_INVALIDARG));
        assert!(!is_profile_cache_stale_status(E_ACCESSDENIED));
        assert!(!is_profile_cache_stale_status(S_OK));

        let cached = domain(FailureKind::Unavailable, CACHED_TIP_DLL_REASON);
        assert!(is_cached_tip_dll_error(&cached));
        let transient = domain(
            FailureKind::Unavailable,
            "text profile must be explicitly enabled for this user",
        );
        assert!(!is_cached_tip_dll_error(&transient));

        assert!(observer_detail(Some("ActivateProfile S_FALSE")).contains("(TSF unavailable:"));
        assert!(observer_detail(None).contains("committed Unicode input"));
    }

    #[test]
    fn native_control_allows_tsf_on_edit_and_detects_readonly_and_dynamic_password_char() {
        const EM_SETPASSWORDCHAR: u32 = 0x00CC;
        const EM_GETPASSWORDCHAR: u32 = 0x00D2;

        assert!(!should_restore_on_cancel(false, false));
        assert!(should_restore_on_cancel(false, true));
        assert!(!should_restore_on_cancel(true, true));

        std::thread::spawn(|| {
            // SAFETY: creates invisible message-only child/popup controls owned
            // exclusively by this test thread; never shown or focused.
            unsafe {
                let make = |class: PCWSTR, style: WINDOW_STYLE| -> HWND {
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        class,
                        PCWSTR::null(),
                        style,
                        0,
                        0,
                        100,
                        24,
                        Some(HWND_MESSAGE),
                        None,
                        None,
                        None,
                    )
                    .unwrap()
                };

                let plain = make(windows::core::w!("EDIT"), WINDOW_STYLE::default());
                assert_eq!(
                    native_control(plain),
                    NativeControl {
                        read_only: false,
                        sensitive: false,
                        unicode_fallback: true,
                    }
                );

                // Dynamic password masking via EM_SETPASSWORDCHAR without ES_PASSWORD style.
                let _ = SendMessageW(
                    plain,
                    EM_SETPASSWORDCHAR,
                    Some(WPARAM(b'*' as usize)),
                    Some(LPARAM(0)),
                );
                assert_eq!(
                    native_control(plain),
                    NativeControl {
                        read_only: false,
                        sensitive: true,
                        unicode_fallback: true,
                    }
                );
                // Querying native_control must NEVER alter the active password char.
                assert_eq!(
                    SendMessageW(plain, EM_GETPASSWORDCHAR, Some(WPARAM(0)), Some(LPARAM(0))).0,
                    b'*' as isize
                );

                let readonly = make(windows::core::w!("EDIT"), WINDOW_STYLE(ES_READONLY as u32));
                assert_eq!(
                    native_control(readonly),
                    NativeControl {
                        read_only: true,
                        sensitive: false,
                        unicode_fallback: true,
                    }
                );

                let password = make(windows::core::w!("EDIT"), WINDOW_STYLE(ES_PASSWORD as u32));
                assert_eq!(
                    native_control(password),
                    NativeControl {
                        read_only: false,
                        sensitive: true,
                        unicode_fallback: true,
                    }
                );

                let other = make(windows::core::w!("STATIC"), WINDOW_STYLE::default());
                assert_eq!(native_control(other), NativeControl::default());

                for hwnd in [plain, readonly, password, other] {
                    let _ = DestroyWindow(hwnd);
                }
            }
        })
        .join()
        .unwrap();
    }
}
